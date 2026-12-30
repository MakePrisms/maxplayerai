//! `maxplayer doctor` — seller environment self-check.
//!
//! Runs a registry of independent checks, each printing `PASS`/`WARN`/`FAIL` plus a one-line fix
//! hint, and exits `0` when nothing FAILed, `1` when any check FAILed (a WARN never fails the exit).
//! Every check runs even when an earlier one fails, so one run surfaces the full picture.

use std::io::Write;

const SUCCESS: i32 = 0;
const FAILURE: i32 = 1;

/// One check outcome. `Warn` is advisory (does not fail the exit); `Fail` does. `Skip` is neither a
/// finding nor a clean bill of health.
///
/// **Why `Skip` is its own status and not a `Pass` with apologetic prose (#1015).** A check that
/// inspected nothing has NOT passed, and the distinction is load-bearing for exactly the checks that
/// refuse to guess: `check_harness_credential_permissions` reports on a directory it resolves, and
/// when it cannot resolve one there is no evidence either way. Rendering that as PASS tells an
/// operator a surface was measured and found sound when it was never looked at — the #715 failure
/// mode. Rendering it as WARN is what #1015 reported: a finding-shaped line with nothing to act on,
/// which trains operators to ignore the check that WILL one day carry a real finding. `Skip` says
/// "not applicable / not verified" out loud, so neither misreading is available.
///
/// Like `Warn`, `Skip` never fails the exit and never blocks boot — [`exit_code`] and
/// [`readiness_ok`] gate on `Fail` alone. It is a REPORTING distinction, not a severity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Status {
    Pass,
    Skip,
    Warn,
    Fail,
}

impl Status {
    fn label(self) -> &'static str {
        match self {
            Status::Pass => "PASS",
            Status::Skip => "SKIP",
            Status::Warn => "WARN",
            Status::Fail => "FAIL",
        }
    }
}

/// A single named check result plus an optional one-line fix hint (shown only when not `Pass`).
#[derive(Debug, Clone)]
struct Check {
    name: String,
    status: Status,
    detail: String,
    hint: Option<String>,
    /// Fault CLASS of a blocking `Fail`, distinct from `status` (which is outcome SEVERITY): `true`
    /// when the failure is a transient dependency blip (a relay/mint briefly unreachable) that a
    /// re-run could clear, `false` when it is an unrecoverable misconfiguration a retry cannot fix.
    /// Read ONLY by the seller boot gate's bounded transient-retry ([`run_readiness_with_retry`]), so
    /// it exists only in builds that carry that gate — a buyer-only (wallet, no-acp) build has none.
    #[cfg(any(feature = "acp", test))]
    transient: bool,
}

impl Check {
    fn new(name: &str, status: Status, detail: impl Into<String>, hint: Option<String>) -> Self {
        Self {
            name: name.to_owned(),
            status,
            detail: detail.into(),
            hint,
            // Default fault class is unrecoverable: only the two dependency-reachability checks
            // opt into transient via `fail_transient`, so every other blocking Fail refuses at once.
            #[cfg(any(feature = "acp", test))]
            transient: false,
        }
    }

    fn pass(name: &str, detail: impl Into<String>) -> Self {
        Self::new(name, Status::Pass, detail, None)
    }

    fn warn(name: &str, detail: impl Into<String>, hint: impl Into<String>) -> Self {
        Self::new(name, Status::Warn, detail, Some(hint.into()))
    }

    /// This check did not run against anything: NOT APPLICABLE to this configuration, or applicable
    /// but UNVERIFIABLE from here. The second argument is a `why:` note, not a `fix:` hint — a skip
    /// has nothing for the operator to repair, and phrasing it as a remedy is how #1015's circular
    /// "fix the agent preset check first" arose on seats where that check had just PASSed.
    ///
    /// Use this ONLY when no evidence was gathered. A check that inspected a real surface and found
    /// it sound is a `pass`; one that found a problem is a `warn` or a `fail`.
    fn skip(name: &str, detail: impl Into<String>, why: impl Into<String>) -> Self {
        Self::new(name, Status::Skip, detail, Some(why.into()))
    }

    fn fail(name: &str, detail: impl Into<String>, hint: impl Into<String>) -> Self {
        Self::new(name, Status::Fail, detail, Some(hint.into()))
    }

    /// A blocking failure whose CAUSE is a transient dependency blip — a relay or mint briefly
    /// unreachable at boot — rather than an unrecoverable misconfiguration. Renders identically to
    /// [`Check::fail`]; the only difference is the `transient` marker the seller boot gate reads to
    /// decide whether a re-run could recover (see [`run_readiness_with_retry`]). In a buyer-only
    /// (wallet, no-acp) build there is no gate and no `transient` field, so this collapses to `fail`.
    fn fail_transient(name: &str, detail: impl Into<String>, hint: impl Into<String>) -> Self {
        let check = Self::fail(name, detail, hint);
        #[cfg(any(feature = "acp", test))]
        let check = Self { transient: true, ..check };
        check
    }

    fn render(&self) -> String {
        let base = format!("{:<4} {} — {}", self.status.label(), self.name, self.detail);
        match &self.hint {
            // A skip's note explains why there was nothing to measure; it is never a remedy, so it
            // is never labelled `fix:` (#1015).
            Some(note) if self.status == Status::Skip => format!("{base} (why: {note})"),
            Some(hint) if self.status != Status::Pass => format!("{base} (fix: {hint})"),
            _ => base,
        }
    }
}

/// Run every check in order, collecting all results — a `Fail` NEVER short-circuits later checks.
fn run_checks(checks: Vec<Box<dyn FnOnce() -> Check>>) -> Vec<Check> {
    checks.into_iter().map(|check| check()).collect()
}

/// Exit code for a set of results: `1` if ANY check FAILed, else `0`. WARN never fails the exit.
fn exit_code(results: &[Check]) -> i32 {
    if results.iter().any(|c| c.status == Status::Fail) {
        FAILURE
    } else {
        SUCCESS
    }
}

/// Boot-readiness verdict over a completed check set: the seller may start only when NO check
/// FAILed. WARN is advisory and never blocks. The pure core of [`sell_readiness_gate`].
// Its only non-test caller is `sell_readiness_gate` (acp); the boot-gate unit tests below also use
// it, so keep it under `test` too — same shape as the seller surface it serves (#360).
#[cfg(any(feature = "acp", test))]
fn readiness_ok(results: &[Check]) -> bool {
    !results.iter().any(|c| c.status == Status::Fail)
}

/// Total readiness-gate evaluations before a still-failing box is refused: one initial pass plus up
/// to `READINESS_MAX_ATTEMPTS - 1` transient re-runs. Bounded so an unrecoverable box still exits (a
/// supervisor can then surface the fault) rather than looping forever.
#[cfg(any(feature = "acp", test))]
const READINESS_MAX_ATTEMPTS: u32 = 5;

/// Linear backoff base: the k-th retry waits `READINESS_BACKOFF_BASE * k`. Named and linear so the
/// wait is operator-visible and predictable rather than an opaque exponential curve.
#[cfg(any(feature = "acp", test))]
const READINESS_BACKOFF_BASE: std::time::Duration = std::time::Duration::from_secs(20);

/// Wait before the retry that follows a just-failed attempt `attempt` (1-based): `BASE * attempt`.
/// Over `READINESS_MAX_ATTEMPTS = 5` that is the four inter-attempt waits 20s + 40s + 60s + 80s =
/// 200s worst case added before a transient box is finally refused.
#[cfg(any(feature = "acp", test))]
fn readiness_backoff(attempt: u32) -> std::time::Duration {
    READINESS_BACKOFF_BASE * attempt
}

/// Whether a failed gate is worth retrying: `true` only when the set has at least one blocking `Fail`
/// AND every blocking `Fail` is `transient`. A single unrecoverable `Fail` (missing key, no mints
/// configured, unresolvable agent/launcher, containment, home perms) ⇒ `false` ⇒ refuse immediately,
/// because re-running cannot fix a misconfiguration and the seat would only burn the whole backoff
/// budget before the same refusal.
#[cfg(any(feature = "acp", test))]
fn transient_retry_worthwhile(results: &[Check]) -> bool {
    let mut saw_blocking_fail = false;
    for check in results.iter().filter(|c| c.status == Status::Fail) {
        saw_blocking_fail = true;
        if !check.transient {
            return false;
        }
    }
    saw_blocking_fail
}

/// Drive the readiness checks with bounded transient-retry, preserving fail-closed EXACTLY: the only
/// new behavior is that a gate whose every blocking failure is transient (a relay/mint blip) is
/// re-run up to `max_attempts` times before the same refuse verdict its caller maps to exit 2. A
/// single unrecoverable blocking failure refuses immediately (no retry, no sleep); exhausting the
/// transient retries refuses identically to a single-pass gate.
///
/// The retry knobs are injected — `run` re-runs the checks, `backoff` maps a just-failed attempt
/// number to a wait, `sleep` performs it — so the schedule and ceiling are unit-tested without real
/// sleeping (tests pass a recording `sleep` and a fake clock). Returns `Ok(())` when the box may
/// start, `Err(())` when it must not.
#[cfg(any(feature = "acp", test))]
fn run_readiness_with_retry(
    mut run: impl FnMut() -> Vec<Check>,
    max_attempts: u32,
    backoff: impl Fn(u32) -> std::time::Duration,
    mut sleep: impl FnMut(std::time::Duration),
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<(), ()> {
    let mut attempt: u32 = 1;
    loop {
        let results = run();
        for result in &results {
            let _ = writeln!(out, "{}", result.render());
        }
        if readiness_ok(&results) {
            let warns = results.iter().filter(|c| c.status == Status::Warn).count();
            // Skips are counted SEPARATELY from warnings and never folded into them: the whole point
            // of the status is that "nothing was measured" must not read as either a finding or a
            // clean result (#1015).
            let skips = results.iter().filter(|c| c.status == Status::Skip).count();
            let _ = writeln!(
                out,
                "readiness OK — {} check(s), {warns} warning(s), {skips} not applicable/not verified; starting seller",
                results.len()
            );
            return Ok(());
        }
        // At least one blocking Fail. Re-run ONLY when every blocking Fail is transient and attempts
        // remain; anything else falls through to the unchanged fail-closed refusal below.
        if attempt < max_attempts && transient_retry_worthwhile(&results) {
            let wait = backoff(attempt);
            let _ = writeln!(
                out,
                "readiness: transient check(s) failed — retry {attempt}/{} in {}s…",
                max_attempts - 1,
                wait.as_secs()
            );
            sleep(wait);
            attempt += 1;
            continue;
        }
        let failures: Vec<&Check> = results.iter().filter(|c| c.status == Status::Fail).collect();
        let _ = writeln!(
            err,
            "\nmaxplayer seller REFUSING to start: {} blocking readiness check(s) failed —",
            failures.len()
        );
        for failure in &failures {
            let _ = writeln!(err, "  {}", failure.render());
        }
        let _ = writeln!(
            err,
            "resolve the item(s) above, then re-run `maxplayer seller serve`. To bypass these checks (NOT recommended), pass --skip-doctor."
        );
        return Err(());
    }
}

#[cfg(feature = "wallet")]
pub(crate) use checks::running_daemons;

#[cfg(feature = "wallet")]
mod checks {
    use std::collections::BTreeMap;
    use std::path::Path;
    use std::time::Duration;

    use maxplayer_core::doctor::{self, RelayProbe};
    use maxplayer_core::home::DEFAULT_MINIBITS_MINT_URL;
    use maxplayer_core::relay_info::{self, ScopedTokenSupport};
    use maxplayer_core::home::{AgentPresetConfig, SandboxConfig, SellerConfig, TelemetryConfig};
    use maxplayer_core::seller_exec::SandboxPolicy;

    use crate::sandbox_probe::{Containment, ContainmentModel};
    use maxplayer_core::seller_git;

    use super::Check;
    use maxplayer_core::agent_presets::AdapterHost;
    use maxplayer_core::seller_agents::{self, AgentRegistry};

    const RELAY_TIMEOUT: Duration = Duration::from_secs(15);
    const MINT_TIMEOUT: Duration = Duration::from_secs(10);
    /// One small JSON document from a host the seat already talks to; a longer wait would only make
    /// a doctor run slower on a relay that is not answering anyway.
    const NIP11_TIMEOUT: Duration = Duration::from_secs(10);
    /// The planned-maintenance flag is asked only after the relay probe already failed; a short wait
    /// keeps a down relay host from doubling the doctor's time.
    const MAINTENANCE_TIMEOUT: Duration = Duration::from_secs(5);

    const CREDENTIAL_HELPER_CHECK: &str = "credential helper";
    const KEY_CHECK: &str = "seller key";
    const RELAY_CHECK: &str = "relay reachability";
    /// Named apart from RELAY_CHECK: that one says the relay answers and authenticates, this one says
    /// what the relay's NIP-11 document promises about a branch-scoped push token's lifetime.
    const RELAY_TOKEN_POLICY_CHECK: &str = "relay token policy";
    const MINT_CHECK: &str = "mint reachability";
    const AGENT_CHECK: &str = "agent preset";
    const TELEMETRY_CHECK: &str = "telemetry";
    const SANDBOX_CHECK: &str = "sandbox launcher";
    /// Named apart from SANDBOX_CHECK: that one says `docker` resolves, this one says the docker IMAGE
    /// the seat will run jobs in is actually available (present locally or pullable).
    const SANDBOX_IMAGE_CHECK: &str = "sandbox image";
    /// Named apart from SANDBOX_CHECK on purpose: one says the launcher exists, the other says it
    /// confines, and a reader scanning the output must be able to tell which one passed.
    const CONTAINMENT_CHECK: &str = "sandbox containment";
    const HOME_PERMS_CHECK: &str = "home permissions";
    /// Named apart from HOME_PERMS_CHECK: that one is the seat home/wallet; this one is the
    /// harness credential directory the cage cannot exclude (#689/#715).
    const HARNESS_CREDS_CHECK: &str = "harness credential permissions";
    const NIX_CHECK: &str = "nix";

    /// Determinate Systems' documented install one-liner — the fix for a box where nix truly is
    /// not installed. `install.sh` prints it in its seller note when nix is missing.
    const DETERMINATE_NIX_INSTALL: &str =
        "curl -fsSL https://install.determinate.systems/nix | sh -s -- install";

    /// Whether nix works on this host. ADVISORY ONLY: it never FAILs, so it never blocks
    /// `maxplayer seller serve` or fails `maxplayer doctor`. #745 once made it a boot gate because
    /// buyer-declared checks environments (`.maxplayer/checks.toml`) were provisioned with
    /// `nix develop` on the seller host. Production no longer provisions one at all — host delivery
    /// refuses it (`checks_env_refused_on_host`) and container delivery never reads it — so a host
    /// nix is not needed to sell. What nix still buys a seat is tooling: the seller measures, at boot,
    /// whether nix works IN THE JOB ENVIRONMENT (the host for a seat with no `[sandbox]`, the
    /// container otherwise) and only then tells the job's agent to get toolchains through it. This
    /// row reports the host side of that, so on a seat with no `[sandbox]` a missing nix is a WARN with
    /// the optional remedy. A seat with a `[sandbox]` never runs this probe: its row is a SKIP (see
    /// `sandboxed_nix`), because the host nix is not where its jobs run.
    ///
    /// The probe EXECUTES `nix --version` rather than looking nix up on PATH — a resolvable but
    /// broken shim must not pass (same reason install.sh's probe runs it). When PATH fails, the
    /// well-known install locations are probed too, so an INSTALLED box whose service environment
    /// merely lacks nix on PATH (a systemd unit does not source a login shell) is reported as the
    /// PATH-skew case it is, never misread as an uninstalled one.
    pub(super) fn check_nix(user_home: Option<std::path::PathBuf>) -> Check {
        if nix_runs("nix") {
            return fold_nix(true, None);
        }
        fold_nix(false, off_path_nix(user_home.as_deref()))
    }

    /// Pure verdict over the two probe legs — the testable core of [`check_nix`]. `on_path` is
    /// "`nix --version` ran from this process's PATH"; `off_path` is a runnable nix found at a
    /// well-known install location despite that. Never a FAIL: either miss is a WARN that says nix
    /// is optional and carries BOTH remedies — the Determinate one-liner AND the PATH-skew fix —
    /// because the probe cannot always tell an uninstalled box from a skewed one; when it CAN (the
    /// off-path leg found a runnable nix) the message leads with "installed, do NOT reinstall" so
    /// the box is never misread as uninstalled.
    pub(super) fn fold_nix(on_path: bool, off_path: Option<std::path::PathBuf>) -> Check {
        if on_path {
            return Check::pass(
                NIX_CHECK,
                "working nix on PATH (`nix --version` ran in this process's environment)",
            );
        }
        match off_path {
            Some(nix) => {
                let bin_dir = nix
                    .parent()
                    .map(|dir| dir.display().to_string())
                    .unwrap_or_else(|| "/nix/var/nix/profiles/default/bin".to_owned());
                Check::warn(
                    NIX_CHECK,
                    format!(
                        "nix IS installed ({} runs) but `nix` is absent from this process's PATH — \
                         the PATH-skew case, not an uninstalled box: a systemd unit does not source \
                         a login shell, so a nix that works in your login shell never reaches the \
                         service environment",
                        nix.display()
                    ),
                    format!(
                        "{NIX_OPTIONAL}. To use it here, do NOT reinstall — put the nix bin dir on the service PATH: `systemctl edit <unit>` \
                         and add `[Service]` `Environment=\"PATH={bin_dir}:/usr/local/bin:/usr/bin:/bin\"`, \
                         then restart the unit (only a box with no nix at all would instead need the \
                         installer: `{DETERMINATE_NIX_INSTALL}`)"
                    ),
                )
            }
            None => Check::warn(
                NIX_CHECK,
                "no working nix: `nix --version` did not run from PATH, and no runnable nix was \
                 found at the well-known install locations (/nix/var/nix/profiles/default/bin, \
                 /run/current-system/sw/bin, ~/.nix-profile/bin)",
                format!(
                    "{NIX_OPTIONAL}. To add it: `{DETERMINATE_NIX_INSTALL}` — or, if nix already works in your \
                     login shell, this is the PATH-skew case (a systemd unit does not source a \
                     login shell, so the login-shell PATH never reaches the service environment): \
                     add the nix bin dir to the unit's PATH, e.g. `systemctl edit <unit>` with \
                     `Environment=\"PATH=/nix/var/nix/profiles/default/bin:/usr/local/bin:/usr/bin:/bin\"`"
                ),
            ),
        }
    }

    /// What a missing nix means for a seat. Shared by the seller WARN rows and the buyer SKIP note.
    const NIX_OPTIONAL: &str = "optional: when nix works where jobs run (this host, for a seat with \
         no [sandbox]), the job prompt tells agents to get toolchains through it (`nix shell`, or \
         `nix develop` for a project flake)";

    /// The nix verdict for a home with no `[seller]` section, as `maxplayer doctor` reports it.
    /// Buying never uses nix, so for a home that only buys a missing nix is NOT APPLICABLE: a
    /// passing probe stays PASS (it is real evidence), and either WARN variant becomes SKIP. The
    /// seller row's own detail and remedy are kept verbatim, so the PATH-skew case still reads
    /// "nix IS installed … do NOT reinstall" rather than being flattened into "install nix".
    pub(super) fn nix_for_buyer_home(check: Check) -> Check {
        if check.status == super::Status::Pass {
            return check;
        }
        let remedy = check.hint.unwrap_or_default();
        Check::skip(
            NIX_CHECK,
            format!("not needed to buy, and this home has no [seller] section — {}", check.detail),
            format!(
                "buying never uses nix, and `maxplayer seller serve` starts without it; for selling it is \
                 {remedy}"
            ),
        )
    }

    /// A runnable nix at a well-known install prefix, probed only after the PATH leg failed. Each
    /// candidate is executed, not merely stat'ed — the point is a nix that would work if PATH
    /// carried it, and a broken shim at a known path proves nothing.
    fn off_path_nix(user_home: Option<&Path>) -> Option<std::path::PathBuf> {
        let mut candidates = vec![
            // Multi-user install (the Determinate installer's default profile).
            std::path::PathBuf::from("/nix/var/nix/profiles/default/bin/nix"),
            // NixOS system profile.
            std::path::PathBuf::from("/run/current-system/sw/bin/nix"),
        ];
        if let Some(home) = user_home {
            // Single-user install profile.
            candidates.push(home.join(".nix-profile/bin/nix"));
        }
        candidates
            .into_iter()
            .find(|nix| nix.is_file() && nix_runs(nix))
    }

    /// True when `program --version` spawns and exits 0, with every stdio stream nulled so the
    /// probe can never block on or pollute the gate's output.
    fn nix_runs(program: impl AsRef<std::ffi::OsStr>) -> bool {
        std::process::Command::new(program)
            .arg("--version")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }

    // Informational only: the seller signs NIP-98 in-process (libgit2 transport), so the
    // external `git-credential-nostr` helper is not required for delivery push / base fetch.
    // We still report whether it resolves (useful for anyone driving raw `git` by hand) but never
    // fail on its absence.
    const OBSOLETE_TRADE_CHECK: &str = "obsolete maxplayer-trade";
    pub(super) const MINT_VERSION_CHECK: &str = "maxplayer-mint version";

    pub(super) const RUNNING_DAEMONS_CHECK: &str = "running daemons";

    /// A buyer or seller daemon running on this home, as `doctor` found it.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(super) struct RunningDaemon {
        pub(super) role: &'static str,
        /// Its pid, when confirmed from here to hold this home's lock (`None`: not visible from here,
        /// or the buyer did not answer `status`).
        pub(super) pid: Option<u32>,
        /// The version it reports (`buyer status`); `None` for the seller, which has no socket.
        pub(super) version: Option<String>,
        /// The file it was started from, against this binary ([`exe_of`]).
        pub(super) exe: Exe,
        /// What could not be checked, reported whatever the version says.
        pub(super) problem: Option<Problem>,
    }

    /// What `doctor` could not check about a running daemon; each kind has its own advice.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(super) enum Problem {
        /// The buyer did not answer `status` in time (it may only be busy).
        NoAnswer(String),
        /// It answered, or its lock was read, but not usably (an RPC error, no version, a bad reply).
        BadAnswer(String),
        /// Its process is not visible from here: another user, another pid namespace, or (a seller
        /// that records no pid, without `/proc/locks`) older than drain or still starting.
        NotVisible(String),
    }

    impl Problem {
        fn text(&self) -> &str {
            match self {
                Self::NoAnswer(text) | Self::BadAnswer(text) | Self::NotVisible(text) => text,
            }
        }
    }

    /// The file a process was started from, against this binary.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(super) enum Exe {
        /// The same file as this binary (same device and inode).
        This,
        /// Deleted or replaced on disk after it started: an upgrade installs a new file over the path.
        Replaced,
        /// Another file that still exists (another install of maxplayer).
        Other(String),
        /// Not readable from here: another user's process, or not Linux.
        Unknown,
    }

    /// Linux: the file `pid` was started from, compared with this binary through `/proc`: by
    /// device and inode, so another install at another path is not mistaken for this one, and a
    /// file replaced on disk reads as replaced (`/proc/<pid>/exe` then ends in ` (deleted)`).
    pub(super) fn exe_of(pid: u32) -> Exe {
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::MetadataExt;
            let exe = format!("/proc/{pid}/exe");
            let Ok(link) = std::fs::read_link(&exe) else {
                return Exe::Unknown;
            };
            if link.to_string_lossy().ends_with(" (deleted)") {
                return Exe::Replaced;
            }
            match (std::fs::metadata(&exe), std::fs::metadata("/proc/self/exe")) {
                (Ok(theirs), Ok(ours)) if (theirs.dev(), theirs.ino()) == (ours.dev(), ours.ino()) => Exe::This,
                (Ok(_), Ok(_)) => Exe::Other(link.display().to_string()),
                _ => Exe::Unknown,
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = pid;
            Exe::Unknown
        }
    }

    /// How long `doctor` waits for the buyer daemon's `status` (each read and write).
    const STATUS_WAIT: Duration = Duration::from_secs(3);

    /// Advisory, report-only, local: whether the buyer daemon, seller daemon or `team watch` running on
    /// this home still runs an older binary. An upgrade replaces the file, not the running processes: `maxplayer mcp`
    /// 0.8.2 and later re-executes itself onto the new file at its next request, but each daemon keeps
    /// the old code until it is restarted, and nothing said so.
    pub(super) fn check_running_daemons(root: &Path) -> Check {
        let mut found = Vec::new();
        found.extend(buyer_daemon(root, STATUS_WAIT));
        found.extend(seller_daemon(root));
        found.extend(team_watch(root));
        check_running_daemons_from(maxplayer_core::version(), &found)
    }

    /// The role and, when readable, the pid of each daemon running on this home (for `maxplayer
    /// update`, which has just replaced the file they were started from).
    pub(crate) fn running_daemons(root: &Path) -> Vec<(&'static str, Option<u32>)> {
        let found = seller_daemon(root)
            .into_iter()
            .chain(buyer_daemon(root, STATUS_WAIT))
            .chain(team_watch(root));
        found.map(|daemon| (daemon.role, daemon.pid)).collect()
    }

    /// The buyer daemon serving this home, if any, as its `status` describes it. Its pid is used
    /// only once confirmed to hold `buyer.lock` from here (a daemon in another pid namespace reports
    /// a pid that names some other process here).
    pub(super) fn buyer_daemon(root: &Path, wait: Duration) -> Option<RunningDaemon> {
        use maxplayer_core::buyer::client::{ClientError, status_within};
        let sock = root.join(maxplayer_core::buyer::SOCKET_FILE);
        let lock = root.join(maxplayer_core::buyer::LOCK_FILE);
        if !crate::daemon::serving(&sock, &lock) {
            return None;
        }
        let unanswered = |problem| Some(RunningDaemon { role: "buyer", pid: None, version: None, exe: Exe::Unknown, problem: Some(problem) });
        let result = match status_within(&sock, wait) {
            Ok(response) => match (response.result, response.error) {
                (Some(result), _) => result,
                (None, error) => {
                    let why = error.map_or_else(|| "no result".to_owned(), |e| e.message);
                    return unanswered(Problem::BadAnswer(format!("answered `status` with an error: {why}")));
                }
            },
            // Stopped between the probe and the call: nothing is running.
            Err(ClientError::NotRunning(_)) => return None,
            Err(ClientError::Timeout(_)) => {
                return unanswered(Problem::NoAnswer(format!("did not answer `status` within {} s", wait.as_secs_f32())));
            }
            Err(error) => return unanswered(Problem::BadAnswer(format!("`status` failed: {error}"))),
        };
        let version = result["version"].as_str().map(str::to_owned);
        let reported = result["pid"].as_u64().and_then(|pid| u32::try_from(pid).ok());
        let pid = reported.filter(|pid| maxplayer_core::seller_node::lock::still_holding(*pid, &lock));
        let problem = match (reported, pid, &version) {
            (_, _, None) => Some(Problem::BadAnswer("answered `status` without a version".to_owned())),
            (None, _, _) => Some(Problem::BadAnswer("answered `status` without a pid".to_owned())),
            (Some(reported), None, _) => Some(Problem::NotVisible(format!(
                "reports pid {reported}, which does not hold its lock from here (another user or pid namespace)"
            ))),
            _ => None,
        };
        Some(RunningDaemon { role: "buyer", pid, version, exe: pid.map_or(Exe::Unknown, exe_of), problem })
    }

    /// The seller node holding this home's seller lock, if any. Its pid is the one it recorded, or
    /// (a seller older than #1299, or one still booting, records none) the one the kernel's lock
    /// table names, each confirmed to hold the lock file from here.
    fn seller_daemon(root: &Path) -> Option<RunningDaemon> {
        use maxplayer_core::seller_node::lock::{self, LockHolder};
        let path = root.join(maxplayer_core::seller_node::LOCK_FILE);
        let daemon = |pid, exe, problem| RunningDaemon { role: "seller", pid, version: None, exe, problem };
        let hidden = |why: &str| {
            daemon(None, Exe::Unknown, Some(Problem::NotVisible(format!("holds the seller lock, but its process is not visible from here ({why})"))))
        };
        match lock::holder(&path) {
            Ok(LockHolder::Free) => None,
            Ok(holder) => Some(match lock::identify(&path) {
                Some(pid) => daemon(Some(pid), exe_of(pid), None),
                None if holder == LockHolder::Unrecorded => {
                    hidden("it recorded no pid: older than `seller drain`, or still starting; or another user or container")
                }
                None => hidden("another user or container"),
            }),
            Err(error) => Some(daemon(None, Exe::Unknown, Some(Problem::BadAnswer(format!("holds a seller lock that could not be read: {error}"))))),
        }
    }

    /// The `maxplayer team watch` running on this home, if any: it holds its lock for as long as it
    /// runs. It reports no version, so its file is what tells (Linux).
    fn team_watch(root: &Path) -> Option<RunningDaemon> {
        let status = maxplayer_team::read_watch_status(root).ok()?;
        if status.state == "not_running" {
            return None;
        }
        let lock = root.join("team").join(maxplayer_team::WATCH_LOCK_FILE);
        let pid = maxplayer_core::seller_node::lock::identify(lock);
        Some(RunningDaemon {
            role: "team watch",
            pid,
            version: None,
            exe: pid.map_or(Exe::Unknown, exe_of),
            // Elsewhere than on Linux no `team watch` can be named: that alone is no warning.
            problem: (cfg!(target_os = "linux") && pid.is_none()).then(|| {
                Problem::NotVisible(
                    "holds its lock, but its process is not visible from here (another user or container)".to_owned(),
                )
            }),
        })
    }

    pub(super) fn check_running_daemons_from(this: &str, found: &[RunningDaemon]) -> Check {
        use std::cmp::Ordering;
        if found.is_empty() {
            return Check::pass(
                RUNNING_DAEMONS_CHECK,
                "no buyer or seller daemon and no team watch is running on this home",
            );
        }
        let (mut old, mut issues, mut fine) = (Vec::new(), Vec::new(), Vec::new());
        let mut old_roles = Vec::new();
        let mut problems: Vec<(&'static str, &Problem)> = Vec::new();
        for daemon in found {
            let name = match daemon.pid {
                Some(pid) => format!("{} daemon pid {pid}", daemon.role),
                None => format!("{} daemon", daemon.role),
            };
            // (stale, text) from what its version and executable say.
            let verdict = match (&daemon.version, &daemon.exe) {
                (Some(version), exe) => match compare_versions(version, this) {
                    Ordering::Less => Some((true, format!("{name} runs {version}"))),
                    Ordering::Greater => Some((false, format!("{name} runs {version}, newer than this binary"))),
                    Ordering::Equal if *exe == Exe::Replaced => {
                        Some((true, format!("{name} runs {version} from a binary that has since been replaced")))
                    }
                    Ordering::Equal => Some((false, format!("{name} ({version})"))),
                },
                (None, Exe::Replaced) => Some((true, format!("{name} runs a binary that has since been replaced"))),
                (None, Exe::Other(path)) => Some((true, format!("{name} was started from {path}, not from this binary's file"))),
                // Without a version, its file alone is no clean bill of health when something
                // else about it could not be checked.
                (None, _) if daemon.problem.is_some() => None,
                (None, Exe::This) => Some((false, format!("{name} (started from this binary's file)"))),
                (None, Exe::Unknown) => Some((false, format!("{name} (version not readable from here)"))),
            };
            match verdict {
                Some((true, text)) => {
                    old.push(text);
                    old_roles.push(daemon.role);
                }
                Some((false, text)) => fine.push(text),
                None => {}
            }
            if let Some(problem) = &daemon.problem {
                issues.push(format!("{name} {}", problem.text()));
                problems.push((daemon.role, problem));
            }
        }
        if old.is_empty() && issues.is_empty() {
            return Check::pass(RUNNING_DAEMONS_CHECK, fine.join("; "));
        }
        let mut detail = old.clone();
        detail.extend(issues);
        detail.extend(fine);
        let mut hint = Vec::new();
        if old_roles.contains(&"seller") {
            hint.push("restart the seller on this version: `maxplayer seller drain` (it finishes what is in flight, then exits; a seller older than drain says so, then stop it with SIGTERM while no job is in flight) and start it again.");
        }
        if old_roles.contains(&"buyer") {
            hint.push("restart the buyer daemon on this version: once `maxplayer buyer status` shows `pending_award_attempts: []` and `unrecorded_confirmed_awards: []`, stop it by its pid and start it again at once (`maxplayer buyer serve`, or the next money tool); it resumes awarding and settling when it starts.");
        }
        if old_roles.contains(&"team watch") {
            hint.push("restart `maxplayer team watch` on this version: stop it by its pid and start it again the same way; it catches up on the messages of the meantime.");
        }
        if !old.is_empty() {
            hint.push("`maxplayer mcp` 0.8.2 and later moves to a new binary on its own; restart an older one.");
        }
        let has = |role: &str, kind: fn(&Problem) -> bool| problems.iter().any(|(r, p)| *r == role && kind(p));
        if has("buyer", |p| matches!(p, Problem::NoAnswer(_))) {
            hint.push("a busy buyer daemon can take over 3 s to answer (`status` reads the wallet); if it stays unresponsive, stop it (`pgrep -af 'buyer serve'`) and the next money tool starts a new one.");
        }
        if has("buyer", |p| matches!(p, Problem::BadAnswer(_))) {
            hint.push("run `maxplayer buyer status` on this home to see the buyer daemon's full answer.");
        }
        if problems.iter().any(|(_, p)| matches!(p, Problem::NotVisible(_))) {
            hint.push("check the version where it runs (`maxplayer --version` as its user or in its container) and restart it there.");
        }
        if has("seller", |p| matches!(p, Problem::BadAnswer(_))) {
            hint.push("check that this user can read the home's `seller.lock`.");
        }
        let summary = if old.is_empty() { detail.join("; ") } else { format!("{}; this binary is maxplayer {this}", detail.join("; ")) };
        Check::warn(RUNNING_DAEMONS_CHECK, summary, hint.join(" "))
    }

    /// Semantic-version order of `running` against `this`; a version that does not parse counts as
    /// older when it differs (an unknown build is not trusted as current).
    fn compare_versions(running: &str, this: &str) -> std::cmp::Ordering {
        match (semver::Version::parse(running), semver::Version::parse(this)) {
            (Ok(running), Ok(this)) => running.cmp(&this),
            _ if running == this => std::cmp::Ordering::Equal,
            _ => std::cmp::Ordering::Less,
        }
    }

    pub(super) const MAXPLAYER_VERSION_CHECK: &str = "maxplayer version";

    /// Advisory, report-only, on every home: whether a newer `maxplayer` is released (GitHub's
    /// latest release, a few seconds at most; `--offline` skips it; a failed check is shown, never
    /// an error). About maxplayer itself only — the same line `maxplayer mint` prints, and it never
    /// mentions the mint: the `maxplayer-mint version` row says when the mint then needs upgrading.
    pub(super) fn check_maxplayer_version() -> Check {
        check_maxplayer_version_from(crate::mint_cli::latest_release(
            super::DOCTOR_OFFLINE.load(std::sync::atomic::Ordering::Relaxed),
        ))
    }

    pub(super) fn check_maxplayer_version_from(latest: crate::mint_cli::Latest) -> Check {
        let this = env!("CARGO_PKG_VERSION");
        match crate::mint_cli::maxplayer_update_notice(&latest) {
            Some(notice) => Check::warn(MAXPLAYER_VERSION_CHECK, format!("maxplayer {this}"), notice),
            // Up to date, not checked, or could not check: shown as such, never a warning or a
            // failure.
            None => Check::pass(
                MAXPLAYER_VERSION_CHECK,
                format!("maxplayer {this}; latest release: {}", latest.describe()),
            ),
        }
    }

    pub(super) const SKILL_VERSIONS_CHECK: &str = "skill versions";

    /// Advisory, report-only, on every home: whether this maxplayer carries a newer version of a
    /// page this agent recorded with `maxplayer skill applied`. No network: the pages are compiled
    /// in. Nothing recorded is a SKIP.
    pub(super) fn check_skill_versions(root: &Path) -> Check {
        check_skill_versions_from(
            root,
            crate::skill::versions::load(root),
            crate::skill::versions::in_a_team(root),
            crate::skill::pages::all(),
        )
    }

    pub(super) fn check_skill_versions_from(
        root: &Path,
        applied: Result<crate::skill::versions::Applied, String>,
        in_a_team: bool,
        pages: &[crate::skill::pages::Page],
    ) -> Check {
        use crate::skill::versions::{State, compare};
        let applied = match applied {
            Ok(applied) => applied,
            Err(message) => {
                return Check::warn(
                    SKILL_VERSIONS_CHECK,
                    message,
                    format!(
                        "fix or delete {}: it only records which skill versions this agent \
                         applied (`maxplayer skill applied <name> <version>`)",
                        crate::skill::versions::applied_path(root).display()
                    ),
                );
            }
        };
        // In a team but nothing recorded: set up before skills had versions, so a copy of
        // team-setup may be stale and nothing could tell. Advisory, like every row here.
        if applied.skills.is_empty() && in_a_team {
            return Check::warn(
                SKILL_VERSIONS_CHECK,
                "in a team, no skill versions recorded",
                format!(
                    "skills now have versions. If you copied team-setup's wake-up prompt or \
                     always-ask list into your own instructions, run {}, update your copy, then run \
                     `maxplayer skill applied maxplayer-team-setup <version>` with that page's \
                     metadata.version",
                    crate::skill::show_command("team-setup")
                ),
            );
        }
        if applied.skills.is_empty() {
            return Check::skip(
                SKILL_VERSIONS_CHECK,
                "no skill versions recorded",
                "an agent that copies part of a skill into its own instructions records it with \
                 `maxplayer skill applied <name> <version>`",
            );
        }
        let count = applied.skills.len();
        let reports = compare(&applied, pages);
        let stale: Vec<String> = reports
            .iter()
            .filter_map(|r| match (r.state, r.page) {
                (State::Newer, Some(page)) => {
                    Some(format!("{} {} → {}", r.name, r.applied, page.version))
                }
                (State::Unpublished, _) => {
                    Some(format!("{} {} is not in this maxplayer", r.name, r.applied))
                }
                _ => None,
            })
            .collect();
        if stale.is_empty() {
            return Check::pass(
                SKILL_VERSIONS_CHECK,
                format!("{count} recorded, none has a newer version"),
            );
        }
        Check::warn(
            SKILL_VERSIONS_CHECK,
            stale.join("; "),
            "run `maxplayer skill check`: it says what to do for each one",
        )
    }

    /// Advisory, report-only: whether the installed `maxplayer-mint` matches this maxplayer. The
    /// mint is version-locked to maxplayer, so an older release means `maxplayer mint upgrade` —
    /// the same notice `maxplayer mint` prints. Local only (no network); not applicable with no
    /// mint installed.
    pub(super) fn check_mint_version() -> Check {
        check_mint_version_from(crate::mint_cli::version_notice())
    }

    pub(super) fn check_mint_version_from(notice: Option<crate::mint_cli::VersionNotice>) -> Check {
        use crate::mint_cli::Relation;
        let Some(notice) = notice else {
            return Check::skip(
                MINT_VERSION_CHECK,
                "no maxplayer-mint installed",
                "only a seller running its own credit mint needs one (`maxplayer mint install`)",
            );
        };
        let what = match (&notice.relation, notice.line.as_deref()) {
            (Relation::Same, Some(line)) => format!("{line} at {}", notice.path.display()),
            (_, Some(line)) => format!(
                "{line} at {} (maxplayer is {})",
                notice.path.display(),
                env!("CARGO_PKG_VERSION")
            ),
            (_, None) => format!("{} did not report a version", notice.path.display()),
        };
        if let Some(notice) = notice.notice() {
            return Check::warn(MINT_VERSION_CHECK, what, notice);
        }
        let dir = notice
            .path
            .parent()
            .map(|d| d.display().to_string())
            .unwrap_or_else(|| ".".into());
        match notice.relation {
            Relation::Same => Check::pass(MINT_VERSION_CHECK, what),
            // Every mint released before 0.8.0 has no `--version` (it prints usage and exits 2), and
            // `maxplayer mint upgrade` refuses a binary it cannot classify.
            _ if notice.line.is_none() => Check::warn(
                MINT_VERSION_CHECK,
                what,
                format!(
                    "a maxplayer-mint older than 0.8.0 reports no version and `maxplayer mint \
                     upgrade` cannot replace it; `maxplayer mint install --force --bin-dir {dir}` \
                     replaces it with {}, keeping <home>/mint/",
                    env!("CARGO_PKG_VERSION")
                ),
            ),
            _ => Check::warn(
                MINT_VERSION_CHECK,
                what,
                format!(
                    "it is not this maxplayer's release; `maxplayer mint install --force --bin-dir {dir}` \
                     replaces it"
                ),
            ),
        }
    }

    /// Advisory, report-only: the standalone `maxplayer-trade` binary (built from source before
    /// trading moved into `maxplayer trade`) left on PATH. It shares this home's trade journal, and
    /// a current journal or serve refuses it, but only deleting it stops someone running it.
    pub(super) fn check_obsolete_trade_binary() -> Check {
        check_obsolete_trade_binary_in(std::env::var_os("PATH"))
    }

    pub(super) fn check_obsolete_trade_binary_in(path: Option<std::ffi::OsString>) -> Check {
        use std::os::unix::fs::PermissionsExt;
        let found: Vec<String> = path
            .map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
            .unwrap_or_default()
            .into_iter()
            .filter(|dir| !dir.as_os_str().is_empty())
            .map(|dir| dir.join("maxplayer-trade"))
            .filter(|f| {
                std::fs::metadata(f).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            })
            .map(|f| f.display().to_string())
            .collect();
        if found.is_empty() {
            Check::pass(OBSOLETE_TRADE_CHECK, "no standalone maxplayer-trade binary on PATH")
        } else {
            Check::warn(
                OBSOLETE_TRADE_CHECK,
                format!("obsolete standalone maxplayer-trade on PATH: {}", found.join(", ")),
                "trading is `maxplayer trade ...` now; delete the old binary (it is refused by current \
                 trade journals and serve, but should not be run)",
            )
        }
    }

    pub(super) fn check_credential_helper() -> Check {
        match seller_git::resolve_git_credential_nostr() {
            Some(path) => Check::pass(
                CREDENTIAL_HELPER_CHECK,
                format!("git-credential-nostr at {} (optional — seller signs NIP-98 in-process)", path.display()),
            ),
            None => Check::pass(
                CREDENTIAL_HELPER_CHECK,
                "git-credential-nostr not found — OK, not required (seller signs NIP-98 in-process via libgit2)",
            ),
        }
    }

    // Blocking (issue #107): a seller can neither sign offers nor NIP-98-authenticate delivery
    // pushes without its key, so `maxplayer seller` refuses to boot when this FAILs. `present` is
    // `home::key_file_present` for the RESOLVED home, and `key_path` is that home's key file — the
    // detail names the file actually inspected rather than a hardcoded `~/.maxplayer/key`, so a
    // multi-home / `--home` run never reports about a home it did not read (issues #216, #265). The
    // key material itself is never read here and never appears in any Check detail.
    pub(super) fn check_seller_key(key_path: &Path, present: bool) -> Check {
        let path = key_path.display();
        if present {
            Check::pass(KEY_CHECK, format!("{path} present"))
        } else {
            Check::fail(
                KEY_CHECK,
                format!("{path} missing — seller has no signing key"),
                "ensure the seller key file exists and is readable (mode 0600) — it is auto-generated on first run",
            )
        }
    }

    pub(super) fn check_relay(relay_url: String, secret: Option<String>) -> Check {
        let Some(secret) = secret else {
            return Check::warn(
                RELAY_CHECK,
                format!("{relay_url}: seller key unreadable — cannot test NIP-42 auth"),
                "ensure ~/.maxplayer/key exists and is readable (mode 0600)",
            );
        };
        let runtime = match build_runtime() {
            Ok(runtime) => runtime,
            Err(error) => return relay_check_verdict(&relay_url, Err(error), None),
        };
        let outcome = runtime.block_on(doctor::probe_relay(&relay_url, &secret, RELAY_TIMEOUT));
        // Only an UNREACHABLE relay asks the host whether the outage is planned: a reachable relay
        // needs no second request, and a bad key or a refused sign-in is this seat's to fix even
        // during an announced window. A loopback relay has no host operator to ask.
        let maintenance = if asks_about_maintenance(&relay_url, &outcome) {
            runtime
                .block_on(maxplayer_core::relay_maintenance::fetch_maintenance(
                    &relay_url,
                    MAINTENANCE_TIMEOUT,
                ))
                .planned()
                .cloned()
        } else {
            None
        };
        relay_check_verdict(&relay_url, outcome, maintenance)
    }

    /// Whether a relay probe outcome is worth asking the host about planned maintenance: only an
    /// unreachable, non-loopback relay. A reachable relay needs no second request, a bad key or a
    /// refused sign-in is this seat's to fix even during an announced window, and a loopback relay
    /// has no host operator to ask.
    pub(super) fn asks_about_maintenance(
        relay_url: &str,
        outcome: &Result<RelayProbe, String>,
    ) -> bool {
        match outcome {
            Ok(_) => false,
            Err(error) => {
                doctor::relay_probe_unreachable(error)
                    && !maxplayer_core::relay_maintenance::is_loopback_relay(relay_url)
            }
        }
    }

    /// The relay row from the probe outcome and, for a failed probe, the host's planned-maintenance
    /// announcement. Split out so every arm is testable without a network.
    pub(super) fn relay_check_verdict(
        relay_url: &str,
        outcome: Result<RelayProbe, String>,
        maintenance: Option<maxplayer_core::relay_maintenance::PlannedMaintenance>,
    ) -> Check {
        match (outcome, maintenance) {
            (Ok(RelayProbe::Authenticated), _) => {
                Check::pass(RELAY_CHECK, format!("{relay_url}: connected + NIP-42 authenticated"))
            }
            (Ok(RelayProbe::ConnectedNoChallenge), _) => Check::pass(
                RELAY_CHECK,
                format!("{relay_url}: connected (relay issued no NIP-42 challenge)"),
            ),
            // Transient: relay reachability is a live dependency, so a boot-time blip (relay
            // restart, momentary network loss) can clear on a re-run — the seller boot gate retries
            // this before refusing, unlike a misconfiguration such as a missing key.
            // Planned: still a transient failure (the seat cannot serve without its relay), but the
            // operator is told it is announced maintenance with an end time, not a misconfiguration.
            (Err(error), Some(planned)) => {
                Check::fail_transient(
                    RELAY_CHECK,
                    format!("{relay_url}: {error}; {}", planned.summary()),
                    format!(
                        "nothing to fix in this seat: the relay operator announced this outage; wait \
                         until {}, then re-run",
                        planned.until
                    ),
                )
            }
            (Err(error), None) => Check::fail_transient(
                RELAY_CHECK,
                format!("{relay_url}: {error}"),
                "check relay_url in config.toml and network/relay availability",
            ),
        }
    }

    /// This seat's effective delivery path, and which of the three states of `[sandbox]
    /// container_delivery` decided it.
    ///
    /// Reads the CONFIG, never the resolved [`SandboxPolicy`]: the policy keeps the verdict only, and
    /// `container_delivery = false`, an absent key under `launcher`, and a seat with no `[sandbox]`
    /// section all resolve to the same `None`. The operator needs the reason, so the reason has to
    /// come from the config. Mirrors the seller boot line
    /// (`maxplayer_core::seller_node::run::delivery_path_line`).
    fn effective_delivery_path(
        sandbox: Option<&SandboxConfig>,
        container_uid: u32,
    ) -> &'static str {
        use maxplayer_core::home::SandboxMode;

        let Some(sandbox) = sandbox else {
            return "delivery path: HOST (no [sandbox] section, so this seat has no container)";
        };
        let root = container_uid == 0;
        match (sandbox.mode, sandbox.container_delivery) {
            (SandboxMode::Docker, None) if root => {
                "delivery path: HOST (this seat's daemon runs as root, uid 0, so its container \
                 would run the job as root; container delivery is not the default for a root seat — \
                 set [sandbox] container_delivery = true to opt in, or run the seller as a non-root \
                 user)"
            }
            (SandboxMode::Docker, Some(true)) if root => {
                "delivery path: CONTAINER ([sandbox] container_delivery = true; WARNING: the daemon \
                 runs as root, uid 0, so the job is root inside the container — run the seller as a \
                 non-root user)"
            }
            (SandboxMode::Docker, None) => {
                "delivery path: CONTAINER (the default for [sandbox] mode = \"docker\"; this seat \
                 does not set container_delivery)"
            }
            (SandboxMode::Docker, Some(true)) => {
                "delivery path: CONTAINER ([sandbox] container_delivery = true)"
            }
            (SandboxMode::Docker, Some(false)) => {
                "delivery path: HOST ([sandbox] container_delivery = false opts out of the docker \
                 default)"
            }
            (SandboxMode::Launcher, _) => {
                "delivery path: HOST ([sandbox] mode = \"launcher\" creates no container)"
            }
        }
    }

    /// What the relay says about the lifetime of a branch-scoped push token, and what that means for
    /// the two `[sandbox] container_delivery_token` modes.
    ///
    /// INFORMATION under `fresh-after-agent`, a GATE under `long-lived`. The split is deliberate.
    /// `fresh-after-agent` mints a fresh 60 s token after the agent exits and depends on no
    /// relay feature, so its row can never block a boot. `long-lived` mints one token up front with a
    /// NIP-40 `expiration` tag, which only works on a relay that honours that tag for a scoped token
    /// (relay Requirement B) — and a relay that does not answers HTTP 401 on the PUSH, the last step
    /// of a paid job. So that mode FAILs here when the relay does not advertise the field, advertises
    /// a smaller cap than this seat is configured for, or cannot be read at all.
    ///
    /// This row also names the seat's EFFECTIVE delivery path, and which of the three states of
    /// `[sandbox] container_delivery` decided it. Container delivery is the default for a docker
    /// seat, so an upgrade moves the path with no config change; this row and the seller boot line
    /// are the two places an operator can read the answer off.
    ///
    /// Costs ONE HTTP GET, and only on a seat that delivers from the container AND pushes to a
    /// relay-git remote. A host-path seat — a launcher seat, or `container_delivery = false` — is
    /// answered from config alone, so it gains no network read for a feature it does not use.
    pub(super) fn check_relay_token_policy(
        relay_url: String,
        git_remote: Option<String>,
        sandbox: Option<SandboxConfig>,
    ) -> Check {
        check_relay_token_policy_in(
            relay_url,
            git_remote,
            sandbox,
            maxplayer_core::seller_exec::job_identity().0,
            |origin| match build_runtime() {
                Ok(runtime) => runtime.block_on(relay_info::fetch_scoped_token_support(
                    origin,
                    NIP11_TIMEOUT,
                )),
                Err(error) => ScopedTokenSupport::Unknown(error),
            },
        )
    }

    /// [`check_relay_token_policy`] over an injected NIP-11 read and container uid, so every arm —
    /// including the unreachable-relay one and the root seat — is testable with no network and as any
    /// user. `container_uid` is the uid the seat's container runs as (`job_identity`): under root the
    /// docker default does not apply, and both the path and the policy here say so.
    pub(super) fn check_relay_token_policy_in(
        relay_url: String,
        git_remote: Option<String>,
        sandbox: Option<SandboxConfig>,
        container_uid: u32,
        probe: impl Fn(&str) -> ScopedTokenSupport,
    ) -> Check {
        use maxplayer_core::home::ContainerDeliveryToken;

        // Read from the CONFIG, not from the resolved policy, because the reason is part of the
        // answer: `container_delivery = false` and a launcher seat both resolve to "no container
        // delivery", and the operator has to know which one this seat is.
        let path = effective_delivery_path(sandbox.as_ref(), container_uid);
        let policy = match SandboxPolicy::from_config_as(sandbox.as_ref(), container_uid) {
            Ok(policy) => policy,
            // An unresolvable [sandbox] is already FAILed by the launcher check; do not double-report.
            Err(_) => return Check::pass(RELAY_TOKEN_POLICY_CHECK, "no resolvable docker executor"),
        };
        let Some(delivery) = policy.container_delivery() else {
            return Check::pass(
                RELAY_TOKEN_POLICY_CHECK,
                format!(
                    "{path} — the host runs the git steps and no scoped push token is minted, so \
                     the relay's token policy does not apply (not asked)"
                ),
            );
        };
        let long_lived = delivery.token == ContainerDeliveryToken::LongLived;
        let Some(git_remote) = git_remote else {
            return Check::pass(
                RELAY_TOKEN_POLICY_CHECK,
                format!(
                    "{path} — no [seller] git_remote to push to, so there is no push token to ask \
                     about"
                ),
            );
        };
        // A public/anonymous https remote takes no NIP-98 header at all, so no scoped token exists
        // whose lifetime a relay could cap. Reported, never failed: nothing is wrong with the seat.
        if !maxplayer_core::delivery_transport::is_relay_git_locator(&git_remote) {
            return Check::pass(
                RELAY_TOKEN_POLICY_CHECK,
                format!(
                    "{path} — the [seller] git remote is not relay-git, so the container pushes \
                     with no scoped token; container_delivery_token = {:?} has no effect on this \
                     seat",
                    delivery.token
                ),
            );
        }
        let support = match relay_info::scoped_token_authority(&relay_url, &git_remote) {
            Ok(origin) => probe(&origin),
            Err(error) => ScopedTokenSupport::Unknown(error),
        };
        // `fresh-after-agent`: report the answer and what it would mean, and PASS whatever it is.
        if !long_lived {
            return Check::pass(
                RELAY_TOKEN_POLICY_CHECK,
                match &support {
                    ScopedTokenSupport::Advertised(secs) => format!(
                        "{path}; relay advertises {}={secs} s — `fresh-after-agent` (in use) works, \
                         and `long-lived` is available up to {secs} s",
                        relay_info::SCOPED_TOKEN_CAP_FIELD
                    ),
                    ScopedTokenSupport::Absent => format!(
                        "{path}; relay advertises no {} — `fresh-after-agent` (in use) works, it \
                         needs no relay feature; `long-lived` needs that field and would be refused \
                         at boot",
                        relay_info::SCOPED_TOKEN_CAP_FIELD
                    ),
                    ScopedTokenSupport::Unknown(reason) => format!(
                        "{path}; relay token policy unknown ({reason}) — `fresh-after-agent` (in \
                         use) works either way; `long-lived` needs {} and would be refused at boot",
                        relay_info::SCOPED_TOKEN_CAP_FIELD
                    ),
                },
            );
        }
        // `long-lived`: the same verdict the seller boot gate refuses on, one run earlier.
        let verdict = relay_info::long_lived_verdict(&support, delivery.token_cap_secs);
        match verdict.measured() {
            None => Check::pass(
                RELAY_TOKEN_POLICY_CHECK,
                format!(
                    "{path}; relay advertises {}={} s, at or above this seat's \
                     container_delivery_token_cap_secs={} s — `long-lived` (in use) is usable, and \
                     `fresh-after-agent` works too",
                    relay_info::SCOPED_TOKEN_CAP_FIELD,
                    support.advertised_secs().unwrap_or_default(),
                    delivery.token_cap_secs
                ),
            ),
            Some(measured) => {
                let detail = format!(
                    "{path}; [sandbox] container_delivery_token = \"long-lived\" is configured, \
                     but {measured} — every job would fail on the PUSH, after the agent ran and \
                     the buyer paid"
                );
                // An UNREADABLE relay is a live-dependency blip the boot gate may re-run, exactly as
                // the relay-reachability row treats one. An ABSENT or too-small cap is the relay
                // telling us what it does: a re-run returns the same answer, so refuse at once.
                if matches!(verdict, relay_info::LongLivedVerdict::Unknown(_)) {
                    Check::fail_transient(
                        RELAY_TOKEN_POLICY_CHECK,
                        detail,
                        relay_info::LongLivedVerdict::FIX,
                    )
                } else {
                    Check::fail(RELAY_TOKEN_POLICY_CHECK, detail, relay_info::LongLivedVerdict::FIX)
                }
            }
        }
    }

    /// Aggregate reachability across the seller's accept-policy mints. The boot question is "can
    /// this seller settle *anywhere*", so it BLOCKS (`Fail`) only when EVERY accepted mint is
    /// unreachable; a single mint down while another is reachable is an advisory `Warn`, never a
    /// boot-blocker. The pure verdict lives in [`fold_mint_reachability`].
    pub(super) fn check_mints(
        mint_urls: Vec<String>,
        relay_url: String,
        secret: Option<String>,
    ) -> Check {
        let probes: Vec<(String, Result<(), String>)> = mint_urls
            .into_iter()
            .map(|url| {
                let outcome = match build_runtime() {
                    Ok(runtime) => runtime.block_on(doctor::probe_mint(
                        &url,
                        &relay_url,
                        secret.as_deref(),
                        MINT_TIMEOUT,
                    )),
                    Err(error) => Err(error),
                };
                (url, outcome.map_err(|error| error.to_string()))
            })
            .collect();
        fold_mint_reachability(&probes)
    }

    /// Pure "can I settle anywhere?" verdict over already-probed accept-policy mints (no I/O — the
    /// testable core of [`check_mints`]). All reachable ⇒ `Pass`; some reachable ⇒ `Warn` (degraded
    /// but can still settle); none reachable (or none configured) ⇒ `Fail` (blocks boot).
    pub(super) fn fold_mint_reachability(probes: &[(String, Result<(), String>)]) -> Check {
        if probes.is_empty() {
            return Check::fail(
                MINT_CHECK,
                "no accepted mints configured — the seller cannot settle anywhere",
                format!(
                    "set [accepted_mints] in config.toml (it defaults to {DEFAULT_MINIBITS_MINT_URL})"
                ),
            );
        }
        let total = probes.len();
        let reachable = probes.iter().filter(|(_, result)| result.is_ok()).count();
        let down: Vec<String> = probes
            .iter()
            .filter_map(|(url, result)| result.as_ref().err().map(|error| format!("{url}: {error}")))
            .collect();
        if down.is_empty() {
            Check::pass(MINT_CHECK, format!("all {total} accepted mint(s) reachable"))
        } else if reachable == 0 {
            // Transient: mints ARE configured but every one is unreachable right now — a dependency
            // blip the boot gate retries, distinct from the no-mints-configured Fail above, which is
            // a misconfiguration a re-run cannot fix and therefore stays a plain (unrecoverable) fail.
            Check::fail_transient(
                MINT_CHECK,
                format!("no accepted mint reachable — cannot settle anywhere ({})", down.join("; ")),
                "check the mint URLs in [accepted_mints] and network availability",
            )
        } else {
            Check::warn(
                MINT_CHECK,
                format!("{reachable}/{total} accepted mint(s) reachable; degraded: {}", down.join("; ")),
                "an accepted mint is unreachable but the seller can still settle at another — check the degraded mint(s)",
            )
        }
    }

    /// Resolve the seller's harness registry EXACTLY the way `SellerNodeRunner::boot` does — via
    /// [`seller_agents::resolve`] on this same config — and report ITS verdict, rather than
    /// re-deriving harness resolution through the PATH-based preset resolver (issue #217). Boot is
    /// the authority (#201): it refuses to advertise work it cannot run, and `--skip-doctor` can
    /// bypass this gate entirely, so the boot-side resolve is the only guaranteed check on a real
    /// launch. Because this lives in [`super::build_checks`], `maxplayer doctor` and the
    /// `sell_readiness_gate` share it.
    ///
    /// This is a RESOLUTION check, not an executability one, and the PASS says so out loud (#470). A
    /// harness that resolves can still fail to run: the rc.3 Bolty seat resolved its `claude` preset,
    /// passed doctor 8/8, then aborted the REAL prove-before-advertise probe because its runtime could
    /// not read /proc and /sys under the Landlock launcher. Resolvable ≠ executable — the same
    /// adjacency as #252's resolvable ≠ authorized — so executability is proven ONLY at the
    /// pre-advertise self-probe at boot (#357), never here, and the PASS detail is labelled so a green
    /// doctor cannot be read as a green probe. (Giving doctor a real exec leg was the alternative;
    /// rejected because `sell` runs this gate AND then the advertise probe, so it would double-probe at
    /// boot and stand up a second probe authority to keep in sync with the fail-closed gate forever.)
    pub(super) fn check_agent_registry(
        seller: Option<SellerConfig>,
        presets: BTreeMap<String, AgentPresetConfig>,
        host: AdapterHost,
    ) -> Check {
        let Some(seller) = seller else {
            return Check::warn(
                AGENT_CHECK,
                "no [seller] section configured",
                "run `maxplayer seller serve --agent <claude|cursor|codex> --rate-sats <n>` once to configure",
            );
        };
        match seller_agents::resolve(&seller, &presets, host) {
            // Fully resolved ⇒ PASS. A partial resolve still BOOTS (it serves with the remainder),
            // so it is an advisory WARN carrying the same loud degrade line boot would print — never
            // a boot-blocking FAIL, because boot does not refuse it.
            Ok(resolved) => match resolved.degrade_line() {
                None => Check::pass(
                    AGENT_CHECK,
                    format!(
                        "{} — RESOLUTION ONLY: this proves the registry resolves the way boot does, \
                         NOT that any harness can deliver; executability is proven at the \
                         pre-advertise self-probe at boot, never here (a resolvable harness can still \
                         fail to run — #470/#252)",
                        describe_registry(&resolved.registry)
                    ),
                ),
                Some(degrade) => Check::warn(
                    AGENT_CHECK,
                    degrade,
                    "install the missing harness adapter(s) or fix [seller] agents / [agents]",
                ),
            },
            // Boot would REFUSE this config; doctor reports the identical refusal.
            Err(error) => Check::fail(
                AGENT_CHECK,
                error.to_string(),
                "set [seller] agents = [\"claude\", …] (or agent_command) and install the harness adapter",
            ),
        }
    }

    /// One-line PASS detail for a resolved registry: the advertised harnesses (in preference order)
    /// and the preferred entry's `argv0`. An unlabelled raw-`agent_command` hatch advertises nothing
    /// honest, so it is named as such.
    fn describe_registry(registry: &AgentRegistry) -> String {
        let argv0 = registry
            .entries()
            .first()
            .and_then(|entry| entry.argv.first())
            .cloned()
            .unwrap_or_default();
        let advertised = registry.advertised();
        if advertised.is_empty() {
            format!("registry resolves (raw agent_command hatch; argv0={argv0})")
        } else {
            format!("registry resolves: {} (preferred argv0={argv0})", advertised.join(", "))
        }
    }

    // Informational only: report the brain/episode telemetry channel's posture — armed?, sink
    // resolvable?, mirror configured? — and never FAIL on it (telemetry is diagnostic, best-effort;
    // a missing sink can never break selling). WARN only when a configured sink argv0 is unresolvable.
    pub(super) fn check_telemetry(telemetry: TelemetryConfig) -> Check {
        if !telemetry.enabled {
            return Check::pass(TELEMETRY_CHECK, "disabled ([telemetry] enabled = false)");
        }
        let mirror = telemetry
            .mirror_file
            .as_ref()
            .map(|p| format!(", mirror_file={}", p.display()))
            .unwrap_or_default();
        let Some(argv0) = telemetry.command.first().cloned() else {
            return Check::pass(
                TELEMETRY_CHECK,
                format!("armed, no sink command configured (episodes.jsonl still captured){mirror}"),
            );
        };
        if argv0_resolvable(&argv0) {
            Check::pass(TELEMETRY_CHECK, format!("armed, sink '{argv0}' resolvable{mirror}"))
        } else {
            Check::warn(
                TELEMETRY_CHECK,
                format!("armed, sink '{argv0}' not found{mirror}"),
                "install the sink command or fix [telemetry] command (telemetry is best-effort)",
            )
        }
    }

    /// The sandbox launcher (`[sandbox] launcher`) must resolve, or the seller advertises a capability
    /// it cannot deliver: a launcher that is neither on PATH nor an existing file makes EVERY awarded
    /// job — and the pre-advertise self-probe — die at spawn with ENOENT before any agent runs
    /// (#357/#358). A pass-through policy (no `[sandbox]` section) launches the agent directly, so
    /// there is nothing to resolve: a no-op Pass, never a spurious Fail.
    pub(super) fn check_sandbox_launcher(sandbox: Option<SandboxConfig>) -> Check {
        check_sandbox_launcher_in(sandbox, container_marker())
    }

    /// The marker a container runtime plants in every container it starts — `Some(path)` when THIS
    /// process is itself containerized. Parsing cgroups is not an alternative: under cgroup v2 a
    /// container's `/proc/1/cgroup` reads `0::/`, byte-identical to the host's.
    fn container_marker() -> Option<&'static str> {
        ["/.dockerenv", "/run/.containerenv"]
            .into_iter()
            .find(|marker| std::path::Path::new(marker).exists())
    }

    /// [`check_sandbox_launcher`] over an injected container marker, so both sides of the
    /// docker-in-docker refusal are testable on a host that is not itself in a container.
    pub(super) fn check_sandbox_launcher_in(
        sandbox: Option<SandboxConfig>,
        container: Option<&str>,
    ) -> Check {
        let policy = match SandboxPolicy::from_config(sandbox.as_ref()) {
            Ok(policy) => policy,
            Err(error) => {
                return Check::fail(
                    SANDBOX_CHECK,
                    format!("[sandbox] does not resolve into an executor: {error}"),
                    "fix the [sandbox] section (or remove it to run unsandboxed)",
                )
            }
        };
        // Under `mode = "docker"` there is no launcher argv; the spawn is `docker run …`, so the
        // same "resolves before it can ENOENT every job" property is asked of `docker` itself.
        if let Some(image) = policy.docker_image() {
            // Docker-in-docker. `docker run -v <host path>:/work` is resolved by the HOST daemon, so
            // a seller that is itself containerized would name a workdir that exists only inside its
            // own filesystem (under compose: `/data/seller-jobs/…` on a named volume). Docker CREATES
            // a missing bind source as an empty directory rather than refusing — so the agent would
            // work in a phantom `/work`, the delivery snapshot would find the seller's real workdir
            // untouched, and the buyer would be charged for an EMPTY tree.
            //
            // Every other docker misconfiguration fails loudly at spawn. This one does not, which is
            // why it is refused here rather than left to be discovered by a paying buyer.
            if let Some(marker) = container {
                return Check::fail(
                    SANDBOX_CHECK,
                    format!(
                        "[sandbox] mode=docker (image '{image}'), but this seller is ITSELF running \
                         in a container ({marker}) — the per-job bind mount would resolve against \
                         the host filesystem, not this one, and a job would deliver an EMPTY tree"
                    ),
                    "run the seller directly on the host to use mode=docker, or switch [sandbox] to a \
                     launcher that confines from inside a container",
                );
            }
            return if argv0_resolvable("docker") {
                Check::pass(
                    SANDBOX_CHECK,
                    format!("[sandbox] mode=docker, image '{image}' — docker resolvable"),
                )
            } else {
                Check::fail(
                    SANDBOX_CHECK,
                    "[sandbox] mode=docker but 'docker' is neither on PATH nor an existing file — \
                     every job would fail at spawn (ENOENT)"
                        .to_owned(),
                    "install docker or switch [sandbox] mode (or remove [sandbox] to run unsandboxed)",
                )
            };
        }
        match policy.launcher().first() {
            None => Check::pass(
                SANDBOX_CHECK,
                "no [sandbox] launcher configured — agent runs directly (unsandboxed)",
            ),
            Some(argv0) if argv0_resolvable(argv0) => {
                Check::pass(SANDBOX_CHECK, format!("launcher '{argv0}' resolvable"))
            }
            Some(argv0) => Check::fail(
                SANDBOX_CHECK,
                format!(
                    "launcher '{argv0}' is neither on PATH nor an existing file — every job and the \
                     pre-advertise self-probe would fail at spawn (ENOENT)"
                ),
                "install the launcher program or fix [sandbox] launcher (or remove [sandbox] to run unsandboxed)",
            ),
        }
    }

    const EGRESS_CHECK: &str = "sandbox egress";

    /// Whether this seat can contain a job's egress when it launches one.
    ///
    /// Containment lives in the job's own network namespace (#797), installed before the job process
    /// exists and gone when it exits. So the state this check used to hunt for — rules configured but
    /// not in force — is no longer representable: a job either starts contained or does not start.
    /// What remains checkable BEFORE a job arrives is whether the namespace can be built at all, and
    /// the answer is the docker network the holder joins.
    pub(super) fn check_sandbox_egress(sandbox: Option<SandboxConfig>) -> Check {
        check_sandbox_egress_in(sandbox, read_sandbox_network)
    }

    /// Whether the configured docker network exists. `Ok(true)`/`Ok(false)` when we could look; `Err`
    /// when we could not (no docker on PATH, daemon unreachable).
    ///
    /// The `Err` arm is deliberately distinct from `Ok(false)`: "the network is absent" and "I could
    /// not ask" are different facts, and reporting the second as the first would send an operator to
    /// create a network that already exists.
    fn read_sandbox_network(network: &str) -> Result<bool, ()> {
        match std::process::Command::new("docker")
            .args(["network", "inspect", network])
            .output()
        {
            Ok(output) if output.status.success() => Ok(true),
            // The daemon distinguishes the two cases in its message, not its exit code: a missing
            // network is reported as such, while a daemon we cannot talk to is an instrument failure.
            Ok(output) => {
                let stderr = String::from_utf8_lossy(&output.stderr).to_ascii_lowercase();
                if stderr.contains("not found") || stderr.contains("no such network") {
                    Ok(false)
                } else {
                    Err(())
                }
            }
            Err(_) => Err(()),
        }
    }

    /// [`check_sandbox_egress`] over an injected network probe, so every branch is testable on a host
    /// with no docker daemon at all.
    pub(super) fn check_sandbox_egress_in(
        sandbox: Option<SandboxConfig>,
        network_exists: impl Fn(&str) -> Result<bool, ()>,
    ) -> Check {
        let policy = match SandboxPolicy::from_config(sandbox.as_ref()) {
            // A config that does not resolve is already FAILed by the launcher check; do not double-report.
            Err(_) => return Check::pass(EGRESS_CHECK, "no resolvable docker executor"),
            Ok(policy) => policy,
        };
        // A host executor has no container to contain. Never a spurious warning.
        if policy.docker_image().is_none() {
            return Check::pass(EGRESS_CHECK, "not a docker executor; no container egress to contain");
        }
        // ADVISORY for every docker seat: this check reports, it does not block. `Status::Warn` is
        // deliberate and is the whole policy of this check — see `boot_gate` and its doc comment,
        // where any `Fail` refuses to start and `Warn` does not.
        //
        // Why it reports rather than blocks, ruled by petar 2026-08-18: this release SHIPS THE WAY
        // to contain a docker seat and does not yet REQUIRE it. Installing the rules is still a
        // manual root command, and there is no packaging that survives a reboot, so a gate here
        // would fail every existing docker seat for a condition it has no automated way to satisfy.
        // Requiring containment is gated on that automation landing first.
        //
        // This block escalated to `Fail` earlier the same day and was returned here, so the reasoning
        // on both sides is kept rather than deleted. The escalation's premise stands and is not
        // withdrawn: a job is a stranger's code whether or not the seat chose its counterparty, so
        // when this does become blocking it applies to EVERY docker seat with no targeted-vs-open-pool
        // distinction. What changed is the ORDER — automate first, then require.
        //
        // Both messages name the exact command and the exact config key, so an operator can act on
        // the warning without reading #797.
        let Some(network) = policy.sandbox_network() else {
            return Check::warn(
                EGRESS_CHECK,
                "docker jobs run on the default bridge with no containment, so a job can reach this \
                 host's services and the seller's LAN (#797)",
                "set `[sandbox] network` to a dedicated docker network; jobs are then contained \
                 automatically at launch, with no root command to run and nothing to reinstall after \
                 a reboot",
            );
        };
        // What this can and cannot answer, stated because the old version of this check answered a
        // different question: the rules are installed per job, into that job's own namespace, so
        // there is no persistent ruleset to read and no drift to detect. A PASS here means "a job
        // launched now CAN be contained", never "a job is contained" — the only thing that
        // establishes containment is a launch, and a launch that cannot establish it FAILS the job.
        match network_exists(network) {
            Ok(true) => {
                // Also assert the policy is not vacuously empty. An empty plan would apply perfectly
                // and contain nothing, which is the failure the sidecar's exit 4 exists to refuse.
                // The resolvers are this seat's CONFIGURED ones and not an empty placeholder,
                // because the count does depend on them — two port-53 rules per resolver — and a
                // render with a resolver input no job will ever use would report a number for a
                // different policy than the one launches install. Where the seat configured none,
                // the resolvers are discovered per launch, so the number is a floor and the message
                // says which case it is rather than certifying either silently.
                let configured_resolvers = policy.dns_servers().to_vec();
                let resolvers_named = configured_resolvers.len();
                let rules = maxplayer_core::sandbox_net::NetPolicy {
                    // A placeholder: the real address is measured per launch. No rule's presence
                    // depends on which address this is.
                    gateway: "172.17.0.1".into(),
                    proxy_ports: policy.proxy_ports(),
                    log_connections: true,
                    dns_resolvers: configured_resolvers,
                }
                .install_plan()
                .len();
                let (count_phrase, resolver_note) = if resolvers_named == 0 {
                    (
                        format!("renders AT LEAST {rules} rules"),
                        "`[sandbox] dns_servers` names no resolver, so each job discovers this \
                         host's own upstreams at launch and adds one udp and one tcp port-53 rule \
                         per discovered resolver on top of that floor — this check does not run \
                         that discovery, so how many resolvers a launch will find is UNVERIFIED \
                         here, and a launch that finds none is refused rather than run without one"
                            .to_owned(),
                    )
                } else {
                    (
                        format!("renders {rules} rules"),
                        format!(
                            "including one udp and one tcp port-53 rule for each of the \
                             {resolvers_named} canonical resolver(s) `[sandbox] dns_servers` \
                             resolves to — the same de-duplicated set every launch installs, not \
                             the raw config list"
                        ),
                    )
                };
                Check::pass(
                    EGRESS_CHECK,
                    format!(
                        "network '{network}' exists and the policy {count_phrase} \
                         ({resolver_note}); each job gets them installed in its own network \
                         namespace before it starts"
                    ),
                )
            }
            // Not "uncontained" — the opposite. Containment fails closed, so a missing network means
            // every docker job FAILS at launch rather than running unprotected. Worth its own message
            // because the operator's symptom is "no job runs", not "a job escaped".
            Ok(false) => Check::warn(
                EGRESS_CHECK,
                format!(
                    "`[sandbox] network` names '{network}', but no such docker network exists — \
                     containment cannot be established, so every docker job will FAIL at launch \
                     rather than run uncontained"
                ),
                format!("create it: `docker network create {network}`"),
            ),
            // An INSTRUMENT limit, not a measured unsafe state: the arms above are things we looked
            // at, this is a thing we could not look at. Kept separate for the day this check becomes
            // blocking — those arms should block then and this one still should not, or a doctor run
            // on a box whose daemon is merely asleep goes red on a correctly configured seat, and a
            // gate that is red on the normal case is a gate that gets skipped.
            Err(()) => Check::warn(
                EGRESS_CHECK,
                format!(
                    "`[sandbox] network` names '{network}', but docker could not be asked whether it \
                     exists, so this is UNVERIFIED rather than ready"
                ),
                "check the docker daemon is running and reachable: `docker network ls`",
            ),
        }
    }

    const CREDENTIAL_CONTAINMENT_CHECK: &str = "sandbox credential containment";

    /// The #647 credential proxy keeps out of a docker container every model-credential variable named
    /// in EITHER registry: the built-in table, and the operator's `[sandbox] file_credentials`. What it
    /// cannot contain is an operator-added `[sandbox] forward_env` variable the daemon does not
    /// recognize — a `MY_AGENT_TOKEN` may be a credential, and the daemon has no way to know, so it
    /// still crosses raw. This surfaces that as a WARN. Advisory — it never blocks boot, because the
    /// operator chose to forward the variable; the fix is theirs.
    ///
    /// The pass string names those two registries rather than claiming "every known credential",
    /// because the scope of this check is exactly what they list — a completeness claim wider than the
    /// registries it enumerates would go quietly false the first time a third source is added.
    pub(super) fn check_sandbox_credential_containment(sandbox: Option<SandboxConfig>) -> Check {
        check_sandbox_credential_containment_in(sandbox, |key| std::env::var(key).ok())
    }

    /// [`check_sandbox_credential_containment`] over an injected environment, so both the contained
    /// and the leaking case are testable without mutating the process environment.
    pub(super) fn check_sandbox_credential_containment_in(
        sandbox: Option<SandboxConfig>,
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Check {
        let policy = match SandboxPolicy::from_config(sandbox.as_ref()) {
            Ok(policy) => policy,
            // A config that does not resolve is already FAILed by the launcher check; do not double-report.
            Err(_) => return Check::pass(CREDENTIAL_CONTAINMENT_CHECK, "no resolvable docker executor"),
        };
        let uncontained =
            maxplayer_core::seller_exec::uncontained_forwarded_credentials(&policy, lookup);
        if uncontained.is_empty() {
            return Check::pass(
                CREDENTIAL_CONTAINMENT_CHECK,
                "every credential in the built-in table and in [sandbox] file_credentials is \
                 contained; no unrecognized forward_env var is set",
            );
        }
        let names = uncontained.join(", ");
        Check::warn(
            CREDENTIAL_CONTAINMENT_CHECK,
            format!(
                "[sandbox] forward_env carries {names} into the container UNCONTAINED — the proxy \
                 contains only known model-credential variables, so if {names} is a secret a \
                 stranger's job can read and reuse it"
            ),
            "remove it from [sandbox] forward_env, or treat that credential as compromised and \
             spend-cap it at the provider",
        )
    }

    /// Whether the docker sandbox image is on hand for the first job.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum ImageAvailability {
        /// `docker image inspect <ref>` succeeded — the image is already pulled locally.
        Present,
        /// Not local, but `docker manifest inspect <ref>` reached it in the registry — `docker run`
        /// will auto-pull it on the first job. Pre-pulling avoids that first-job latency.
        Pullable,
        /// Neither local nor reachable in the registry (not yet published, wrong ref, auth, or no
        /// network). The operator has to act before a job can run.
        Absent,
        /// A probe did not finish inside [`DOCKER_PROBE_TIMEOUT`] and was killed. Carries the command
        /// that hung. **This is not evidence about the image** — kept apart from `Absent` so the
        /// verdict cannot claim the registry was unreachable when nothing was ever asked.
        Indeterminate(&'static str),
    }

    /// The docker sandbox image the seat runs jobs in must be present locally or pullable, or the
    /// FIRST awarded job stalls (or fails) on an image `docker run` cannot find. `check_sandbox_launcher`
    /// one layer out only proves `docker` itself resolves; the image is a separate object with its own
    /// failure mode. Under a non-docker policy there is no image, so this is a no-op Pass.
    ///
    /// On absence the check prints the EXACT `docker pull <ref>` command, so the operator acts without
    /// reading source — and running it surfaces the real reason (unpublished, auth, offline) directly.
    pub(super) fn check_sandbox_image(sandbox: Option<SandboxConfig>) -> Check {
        let policy = match SandboxPolicy::from_config(sandbox.as_ref()) {
            Ok(policy) => policy,
            // The launcher check already reports an unresolvable [sandbox]; don't double-fail here.
            Err(_) => return Check::pass(SANDBOX_IMAGE_CHECK, "no docker image to check"),
        };
        let Some(image) = policy.docker_image() else {
            return Check::pass(SANDBOX_IMAGE_CHECK, "no docker image to check (not mode=docker)");
        };
        // Only probe the image once docker itself resolves — otherwise the inspect would ENOENT and be
        // misread as an absent image. A missing docker is the launcher check's verdict, not this one's.
        if !argv0_resolvable("docker") {
            return Check::pass(
                SANDBOX_IMAGE_CHECK,
                format!("docker not resolvable; image '{image}' unchecked (see sandbox launcher)"),
            );
        }
        fold_sandbox_image(image, probe_image_availability(image))
    }

    /// Turn a probed [`ImageAvailability`] into a Check. Pure, so the verdict wording — and the exact
    /// `docker pull` hint on absence — is testable without a docker daemon.
    pub(super) fn fold_sandbox_image(image: &str, availability: ImageAvailability) -> Check {
        let pull = format!("docker pull {image}");
        match availability {
            ImageAvailability::Present => {
                Check::pass(SANDBOX_IMAGE_CHECK, format!("image '{image}' present locally"))
            }
            ImageAvailability::Pullable => Check::warn(
                SANDBOX_IMAGE_CHECK,
                format!(
                    "image '{image}' is not present locally but is pullable — docker will fetch it on \
                     the first job"
                ),
                format!("pre-pull to avoid a first-job delay: {pull}"),
            ),
            ImageAvailability::Absent => Check::fail(
                SANDBOX_IMAGE_CHECK,
                format!(
                    "image '{image}' is not present locally and could not be reached in the registry — \
                     the first awarded job would fail to start"
                ),
                pull,
            ),
            // WARN, not FAIL: we never learned anything about the image, and a FAIL here would
            // report a registry problem the check never observed.
            ImageAvailability::Indeterminate(command) => Check::warn(
                SANDBOX_IMAGE_CHECK,
                format!(
                    "`{command}` did not return within {}s, so image '{image}' is unverified — on \
                     macOS this is usually Docker Desktop's credential helper waiting for a keychain \
                     prompt that a non-interactive run never answers",
                    DOCKER_PROBE_TIMEOUT.as_secs()
                ),
                format!("run `{command} {image}` yourself to see what it waits on, then: {pull}"),
            ),
        }
    }

    /// How long one `docker` probe gets before the check gives up on it.
    ///
    /// `docker image inspect` is a local lookup that returns in milliseconds and `docker manifest
    /// inspect` is a single registry HEAD, so ten seconds is generous for both. The bound exists for
    /// the case where neither returns at all: Docker Desktop's default `credsStore` shells out to a
    /// credential helper, and that helper can wait indefinitely for a keychain or UI response that a
    /// non-interactive `doctor` run will never supply.
    const DOCKER_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

    /// What one bounded `docker` probe did.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum ProbeOutcome {
        /// Exited 0.
        Ok,
        /// Ran to completion and exited non-zero, or could not be spawned.
        Failed,
        /// Still running at the deadline; killed. Says nothing about the image.
        TimedOut,
    }

    /// Probe whether `image` is present locally or pullable.
    ///
    /// Every stdio stream is nulled so the gate's own output is never polluted, and each probe is
    /// bounded by [`DOCKER_PROBE_TIMEOUT`] so a docker that never returns cannot hang the run.
    /// Nulling stdio alone does not give that second property — it prevents a pipe-buffer stall, not
    /// a child that simply never exits.
    ///
    /// A timeout is reported as [`ImageAvailability::Indeterminate`], never folded into `Absent`: a
    /// probe that did not finish has learned nothing about the image, and saying "not reachable"
    /// would send the operator after the wrong fault.
    fn probe_image_availability(image: &str) -> ImageAvailability {
        match docker_probe(&["image", "inspect", image]) {
            ProbeOutcome::Ok => return ImageAvailability::Present,
            ProbeOutcome::TimedOut => {
                return ImageAvailability::Indeterminate("docker image inspect")
            }
            ProbeOutcome::Failed => {}
        }
        match docker_probe(&["manifest", "inspect", image]) {
            ProbeOutcome::Ok => ImageAvailability::Pullable,
            ProbeOutcome::TimedOut => ImageAvailability::Indeterminate("docker manifest inspect"),
            ProbeOutcome::Failed => ImageAvailability::Absent,
        }
    }

    /// Run `docker <args>` with all stdio nulled, bounded by [`DOCKER_PROBE_TIMEOUT`].
    fn docker_probe(args: &[&str]) -> ProbeOutcome {
        let mut command = std::process::Command::new("docker");
        command.args(args);
        run_bounded(&mut command, DOCKER_PROBE_TIMEOUT)
    }

    /// Spawn `command` with every stdio stream nulled and wait at most `timeout` for it.
    ///
    /// On expiry the child is killed and reaped, so a probe never leaves a process behind. Split out
    /// from [`docker_probe`] and taking the `Command` so the bound itself is testable without docker.
    pub(super) fn run_bounded(
        command: &mut std::process::Command,
        timeout: Duration,
    ) -> ProbeOutcome {
        let mut child = match command
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        {
            Ok(child) => child,
            Err(_) => return ProbeOutcome::Failed,
        };

        let deadline = std::time::Instant::now() + timeout;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    return if status.success() {
                        ProbeOutcome::Ok
                    } else {
                        ProbeOutcome::Failed
                    }
                }
                Ok(None) => {
                    if std::time::Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        return ProbeOutcome::TimedOut;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(_) => return ProbeOutcome::Failed,
            }
        }
    }

    const SANDBOX_ENGINE_CHECK: &str = "sandbox engine floor";

    /// The first Docker Engine whose default seccomp profile BLOCKS the `io_uring` family.
    ///
    /// Derived from moby itself rather than from a changelog summary, because the obvious reading is
    /// wrong in the clearing direction. [moby/moby#46762] ("seccomp: block io_uring_* syscalls in
    /// default profile", milestone 25.0.0, merged 2023-11-02) removes exactly three entries —
    /// `io_uring_enter`, `io_uring_register`, `io_uring_setup` — from the allowlist in
    /// `profiles/seccomp/default_linux.go`. The profile's `defaultAction` is `SCMP_ACT_ERRNO`, so
    /// removal from the allowlist IS the block. The shipped `profiles/seccomp/default.json` carries
    /// three `io_uring` occurrences at v20.10.24, v23.0.0, v24.0.0 and v24.0.9, and zero at v25.0.0
    /// and v26.0.0; the commit is not on the v24 branch, so there is no 24.0.x backport to admit.
    ///
    /// The ADR calls this "a 2023 hardening". True of the COMMIT (2023-11-02), not of the release —
    /// it first ships in 25.0.0 (January 2024). A seat reasoning "2023, so Docker 24 (May 2023) has
    /// it" lands one major version too low, and that error CLEARS an exposed seat.
    ///
    /// Sharper than "older Engines merely lack the block": [moby/moby#39415] ADDED these three
    /// syscalls to the allowlist in 2019 and the revert ([moby/moby#41223]) was closed UNMERGED, so
    /// every Engine from 2019 through 24.x explicitly PERMITS io_uring. Below the floor the profile
    /// is not silent about io_uring — it allows it.
    const DOCKER_ENGINE_FLOOR: EngineVersion = EngineVersion { major: 25, minor: 0, patch: 0 };

    /// A Docker Engine version, ordered by (major, minor, patch) — derived `Ord` over the fields in
    /// declaration order is exactly that comparison.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
    pub(super) struct EngineVersion {
        major: u32,
        minor: u32,
        patch: u32,
    }

    impl EngineVersion {
        /// Parse the leading `MAJOR[.MINOR[.PATCH]]` of a reported version.
        ///
        /// Lenient about what FOLLOWS the digits (`24.0.7-ce`, `25.0.3+dfsg1`, a vendor build suffix)
        /// and strict about the digits themselves: a string with no leading integer is `None`, never a
        /// silent `0.0.0`. A `0.0.0` would sort BELOW the floor and report an unreadable version as a
        /// confident "too old" — a wrong answer where the honest one is "unknown".
        pub(super) fn parse(reported: &str) -> Option<Self> {
            let mut fields = reported.trim().trim_start_matches('v').split('.');
            Some(Self {
                major: leading_number(fields.next()?)?,
                minor: fields.next().and_then(leading_number).unwrap_or(0),
                patch: fields.next().and_then(leading_number).unwrap_or(0),
            })
        }
    }

    impl std::fmt::Display for EngineVersion {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
        }
    }

    /// The leading run of ASCII digits in `field`, so `7-ce` reads as 7. `None` when the field opens
    /// with no digit — never 0, so "unparseable" stays distinguishable from "zero".
    fn leading_number(field: &str) -> Option<u32> {
        let digits: String =
            field.trim().chars().take_while(|character| character.is_ascii_digit()).collect();
        digits.parse().ok()
    }

    /// What `docker version` reported for the SERVER, or why no version could be read.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(super) enum EngineProbe {
        /// The daemon answered with a version that parsed.
        Reported(EngineVersion),
        /// The daemon was unreachable, or answered something no version parses from. Carries the
        /// operator-facing reason, so the WARN says which of the two happened.
        Unreadable(String),
    }

    /// The Docker Engine must be new enough that its DEFAULT seccomp profile blocks `io_uring`.
    ///
    /// `docs/SANDBOXING.md` §4 declines to hand-write a seccomp profile on purpose — dev toolchains
    /// touch a broad, shifting syscall surface — which leaves the Engine default as the ONLY filter
    /// standing on a non-gVisor seat. That reasoning silently assumes an Engine at or above
    /// [`DOCKER_ENGINE_FLOOR`]; below it the seat runs strangers' code with a recurring
    /// kernel-exploit surface explicitly allowed, and until this check nothing said so.
    ///
    /// WARN for a seat only its named buyers can reach, FAIL for one strangers can — the same
    /// exposure split [`check_home_permissions`] and [`check_sandbox_containment`] apply, for the
    /// same reason: an open surface means executing code posted by someone nobody chose. ⛔The
    /// severity turns on [`SeatExposure::serves_strangers`], NOT on open-pool claiming alone —
    /// `accept_open_targeted` puts the same strangers' code on the same kernel.
    pub(super) fn check_sandbox_engine_floor(
        sandbox: Option<SandboxConfig>,
        serves_strangers: bool,
    ) -> Check {
        let runtime = sandbox.as_ref().and_then(|sandbox| sandbox.runtime.clone());
        let policy = match SandboxPolicy::from_config(sandbox.as_ref()) {
            Ok(policy) => policy,
            // An unresolvable [sandbox] is already FAILed by the launcher check; don't double-report.
            Err(_) => {
                return Check::pass(SANDBOX_ENGINE_CHECK, "no docker executor to version-check")
            }
        };
        if policy.docker_image().is_none() {
            return Check::pass(SANDBOX_ENGINE_CHECK, "no Engine floor to check (not mode=docker)");
        }
        // Same ordering rule as check_sandbox_image: probe only once docker itself resolves, or the
        // spawn would ENOENT and be misreported as an unreadable Engine version. A missing docker is
        // the launcher check's verdict, not this one's.
        if !argv0_resolvable("docker") {
            return Check::pass(
                SANDBOX_ENGINE_CHECK,
                "docker not resolvable; Engine version unchecked (see sandbox launcher)",
            );
        }
        fold_sandbox_engine_floor(&probe_engine_version(), runtime.as_deref(), serves_strangers)
    }

    /// Turn a probed Engine version into a Check. Pure, so every verdict — including the below-floor
    /// wording an exposed operator actually has to read — is testable with no docker daemon present.
    pub(super) fn fold_sandbox_engine_floor(
        probe: &EngineProbe,
        runtime: Option<&str>,
        serves_strangers: bool,
    ) -> Check {
        let floor = DOCKER_ENGINE_FLOOR;
        // gVisor filters syscalls in the Sentry and does not apply the OCI seccomp profile at all
        // unless `--oci-seccomp` is set, so on a runsc seat the Engine default governs nothing and no
        // Engine version could change this verdict. Answered before the probe, not after it.
        if runtime.map(str::trim) == Some("runsc") {
            return Check::pass(
                SANDBOX_ENGINE_CHECK,
                format!(
                    "runtime = \"runsc\" — gVisor filters syscalls itself and ignores the OCI seccomp \
                     profile, so the Engine {floor} io_uring floor does not govern this seat"
                ),
            );
        }
        match probe {
            // Unknown is reported, never assumed. A silent Pass here would make the check quietest
            // exactly when it has learned least — and an operator whose daemon is down would read a
            // clean gate as "my Engine is fine".
            EngineProbe::Unreadable(reason) => Check::warn(
                SANDBOX_ENGINE_CHECK,
                format!(
                    "could not read the Docker Engine version ({reason}) — cannot confirm this seat \
                     has the io_uring seccomp block that first shipped in Engine {floor}"
                ),
                "start the docker daemon, then re-run `maxplayer doctor`; or read it by hand with \
                 `docker version --format '{{.Server.Version}}'`",
            ),
            EngineProbe::Reported(version) if *version >= floor => Check::pass(
                SANDBOX_ENGINE_CHECK,
                format!(
                    "Docker Engine {version} ≥ {floor} — the default seccomp profile blocks \
                     io_uring_setup/io_uring_enter/io_uring_register"
                ),
            ),
            EngineProbe::Reported(version) => {
                let detail = format!(
                    "Docker Engine {version} is BELOW the {floor} floor — its default seccomp profile \
                     still ALLOWS io_uring_setup/io_uring_enter/io_uring_register (allowlisted since \
                     2019, blocked only in {floor}), so a job reaches a recurring kernel-exploit \
                     surface docs/SANDBOXING.md §4 assumes is closed"
                );
                let hint = format!(
                    "upgrade the Docker Engine to {floor} or newer; on Linux, [sandbox] runtime = \
                     \"runsc\" (gVisor) also removes the exposure"
                );
                if serves_strangers {
                    Check::fail(SANDBOX_ENGINE_CHECK, detail, hint)
                } else {
                    Check::warn(SANDBOX_ENGINE_CHECK, detail, hint)
                }
            }
        }
    }

    const SANDBOX_RUNSC_SESSIONS_CHECK: &str = "sandbox runsc sessions";

    /// Session jobs §5.6: the SAME verdict the seller's claim path reaches
    /// ([`maxplayer_core::session::runsc_overlay_gate`]), from the same probe. A docker + runsc seat
    /// with `[sessions] enabled` advertises sessions only when the runtime named `runsc` runs with
    /// `--overlay2=none`; otherwise it fails closed and keeps taking single-turn jobs.
    ///
    /// FAIL when docker ANSWERED and shows the seat cannot keep a session (`runsc` without the flag,
    /// or no `runsc` registered) AND the operator wrote `[sessions] enabled = true`: they asked for
    /// sessions, and a seat that silently runs without them is a misconfiguration nobody notices.
    /// FAIL blocks the seller boot until the flag is set or `enabled = true` is removed. The same
    /// verdict on a seat where sessions are on only because `enabled` is unset (the default) is a
    /// WARN: the operator never chose sessions, so an upgrade must not stop the seat from booting;
    /// it runs single-turn jobs. WARN too when docker could not confirm either way (unreadable,
    /// timed out, unparseable): that can be a passing daemon hiccup, so the seat starts single-turn
    /// and the heartbeat re-probes.
    pub(super) fn check_sandbox_runsc_sessions(
        sandbox: Option<SandboxConfig>,
        sessions: maxplayer_core::home::SessionsConfig,
    ) -> Check {
        check_sandbox_runsc_sessions_with(sandbox, sessions, probe_docker_runtimes)
    }

    /// [`check_sandbox_runsc_sessions`] with the `docker info` read injected. Called only for a seat
    /// the gate applies to, so a test can prove the scoping with a probe that would close it.
    pub(super) fn check_sandbox_runsc_sessions_with(
        sandbox: Option<SandboxConfig>,
        sessions: maxplayer_core::home::SessionsConfig,
        probe: impl FnOnce() -> Result<String, String>,
    ) -> Check {
        use maxplayer_core::session::{
            RunscOverlayGate, runsc_overlay_gate, runsc_overlay_gate_applies,
        };
        if !runsc_overlay_gate_applies(
            sandbox.as_ref(),
            &sessions,
            maxplayer_core::seller_exec::job_identity().0,
        ) {
            return Check::pass(
                SANDBOX_RUNSC_SESSIONS_CHECK,
                "not a docker + runsc container-delivery seat with sessions on; no runsc overlay gate",
            );
        }
        let probed = probe();
        let chosen = sessions.explicitly_enabled();
        match runsc_overlay_gate(true, probed.as_deref().map_err(String::as_str)) {
            RunscOverlayGate::NotApplicable | RunscOverlayGate::Open => Check::pass(
                SANDBOX_RUNSC_SESSIONS_CHECK,
                "runsc runs with --overlay2=none — session jobs are advertised",
            ),
            RunscOverlayGate::Closed {
                reason,
                fix,
                misconfigured: true,
            } if !chosen => Check::warn(
                SANDBOX_RUNSC_SESSIONS_CHECK,
                format!(
                    "session jobs are NOT advertised on this runsc seat (single-turn jobs continue): \
                     {reason}. Sessions are on by default; set the flag to offer them. Do not set \
                     [sessions] enabled = false to silence this: it also stops hook agents in this \
                     home from taking follow-up turns and removes the buyer's reply tool"
                ),
                fix,
            ),
            RunscOverlayGate::Closed {
                reason,
                fix,
                misconfigured: true,
            } => Check::fail(
                SANDBOX_RUNSC_SESSIONS_CHECK,
                format!(
                    "[sessions] enabled = true but this runsc seat cannot keep a session past turn 1: \
                     {reason}. Set the flag, or remove enabled = true from [sessions] to run \
                     single-turn only (setting it to false also stops hook agents in this home \
                     from taking follow-up turns and removes the buyer's reply tool)"
                ),
                fix,
            ),
            RunscOverlayGate::Closed {
                reason,
                fix,
                misconfigured: false,
            } => Check::warn(
                SANDBOX_RUNSC_SESSIONS_CHECK,
                format!(
                    "session jobs are NOT advertised on this seat until docker confirms the flag \
                     (single-turn jobs continue): {reason}"
                ),
                fix,
            ),
        }
    }

    /// `docker info --format '{{json .Runtimes}}'`: the daemon's runtimes and their args. `Err`
    /// when docker cannot be run, the daemon does not answer, or it takes longer than
    /// [`DOCKER_PROBE_TIMEOUT`] (the same 10s the seller's own gate probe allows).
    fn probe_docker_runtimes() -> Result<String, String> {
        if !argv0_resolvable("docker") {
            return Err("docker is not on PATH".to_owned());
        }
        let mut command = std::process::Command::new("docker");
        command.args(["info", "--format", "{{json .Runtimes}}"]);
        read_stdout_bounded(&mut command, DOCKER_PROBE_TIMEOUT)
    }

    /// Run `command` with stdin and stderr nulled, capture its stdout, and wait at most `timeout`.
    /// On expiry the child is killed and reaped and the read is an `Err`, which closes the runsc
    /// gate (WARN) instead of hanging `doctor` and the seller's boot readiness gate.
    pub(super) fn read_stdout_bounded(
        command: &mut std::process::Command,
        timeout: Duration,
    ) -> Result<String, String> {
        let mut child = command
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|error| format!("could not run docker: {error}"))?;
        let Some(mut stdout) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err("could not read docker's output".to_owned());
        };
        // Read on a thread so a large answer cannot fill the pipe and stall the child.
        let reader = std::thread::spawn(move || {
            let mut out = Vec::new();
            let _ = std::io::Read::read_to_end(&mut stdout, &mut out);
            out
        });
        let deadline = std::time::Instant::now() + timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if std::time::Instant::now() >= deadline => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "docker info did not answer within {}s",
                        timeout.as_secs()
                    ));
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(50)),
                Err(error) => return Err(format!("could not wait for docker: {error}")),
            }
        };
        let out = reader.join().unwrap_or_default();
        if !status.success() {
            return Err(
                "docker daemon did not answer `docker info` (not running, or not permitted)"
                    .to_owned(),
            );
        }
        Ok(String::from_utf8_lossy(&out).into_owned())
    }

    /// Ask the daemon for the SERVER version — the Engine that applies the seccomp profile.
    ///
    /// `{{.Server.Version}}`, never `{{.Client.Version}}`: the client is a separate program that can
    /// be a different version, and against a remote `DOCKER_HOST` it describes the wrong machine
    /// entirely. The client version is a value sitting NEXT TO the property this check is about.
    fn probe_engine_version() -> EngineProbe {
        let probe = std::process::Command::new("docker")
            .args(["version", "--format", "{{.Server.Version}}"])
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output();
        let probe = match probe {
            Ok(probe) => probe,
            Err(error) => return EngineProbe::Unreadable(format!("could not run docker: {error}")),
        };
        // `docker version` prints the CLIENT block and then exits non-zero when the daemon does not
        // answer, so a populated stdout is not evidence of a server reply. The status is the signal.
        if !probe.status.success() {
            return EngineProbe::Unreadable(
                "docker daemon did not answer `docker version` (not running, or not permitted)"
                    .to_owned(),
            );
        }
        let reported = String::from_utf8_lossy(&probe.stdout).trim().to_owned();
        match EngineVersion::parse(&reported) {
            Some(version) => EngineProbe::Reported(version),
            None => EngineProbe::Unreadable(format!("unrecognized version string '{reported}'")),
        }
    }

    /// WHICH strangers can reach this seat — the property the containment, engine-floor and
    /// permissions checks are all actually about.
    ///
    /// ⛔ THE TWO SURFACES ARE SEPARATE AND EITHER ONE ALONE PUTS STRANGER-WRITTEN CODE ON THIS BOX.
    /// These checks used to take a bare `claims_open_pool`, which was a sound proxy only while an
    /// empty `accept_offers_only_from` meant accept-all: back then "targeted-only" could not be
    /// narrowed, so the pool flag was the only axis there was. With `accept_open_targeted` the
    /// axes come apart — a seat can now be genuinely closed (it named its buyers) or open to
    /// strangers WITHOUT claiming the pool — and a single flag can no longer name either state.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) struct SeatExposure {
        /// Claims untargeted offers from the open pool.
        pub(super) open_pool: bool,
        /// Accepts targeted offers from buyers the operator never named.
        pub(super) open_targeted: bool,
        /// How many `accept_offers_only_from` entries can actually match a buyer off the wire.
        /// Part of the exposure rather than context carried beside it, because a populated
        /// allowlist decides who reaches the seat just as directly as either flag does.
        pub(super) named_buyers: usize,
        /// Entries that can never match anything — wrong length, wrong charset, capitalised, or 64
        /// lowercase hex characters that are not a secp256k1 x-only key.
        ///
        /// ⛔ THE LAST CASE IS THE ONE A SHAPE-ONLY DESCRIPTION MISSES, AND IT IS NOT AN EDGE CASE:
        /// roughly half of all 64-hex values have no curve point, so a hand-typed key is more likely
        /// to land here than in any of the first three. `buyer_pubkey_is_reachable` is what counts
        /// this field, so a description that stops at shape under-describes what it counts.
        ///
        /// ⛔ THESE FENCE NOTHING SINCE #923, AND THAT IS WHY THEY ARE STILL COUNTED. An entry that
        /// can never match admits nobody, and it no longer shuts anything either — so a list of
        /// junk degrades to "no buyers named" rather than to deny-all. It is reported because the
        /// operator believes those entries are a route in and they are not; it is NOT part of the
        /// stranger-facing answer, which reads the open flags alone.
        pub(super) unusable_buyers: usize,
    }

    impl SeatExposure {
        /// A seat only its named buyers can reach.
        pub(super) const CLOSED: Self =
            Self { open_pool: false, open_targeted: false, named_buyers: 0, unusable_buyers: 0 };

        /// Whether the operator listed ANY buyer. The fence turns on emptiness, never on validity.
        pub(super) fn allowlist_populated(self) -> bool {
            self.named_buyers + self.unusable_buyers > 0
        }

        /// Nobody at all can reach this seat: no entry that matches, and no open surface that the
        /// fence has not shut. The state the whole reachability check exists to name.
        pub(super) fn is_unreachable(self) -> bool {
            self.named_buyers == 0 && !self.serves_strangers()
        }

        /// True when SOME counterparty the operator never chose can get code onto this box. This —
        /// not the pool flag, and since #923 not the allowlist either — is what raises a containment
        /// finding from advisory to BLOCKING.
        ///
        /// ⛔ DERIVED FROM ONE QUESTION: can a buyer the allowlist does not name be admitted? Since
        /// #923 the three admission controls are ADDITIVE, so `accept_offers_only_from` admits the
        /// buyers it lists and vetoes nothing beside it. `accept_open_targeted` admits an unnamed
        /// buyer on the targeted surface, `claim_open_pool` admits one from the open pool, and each
        /// fires on its own whatever the list holds. So EITHER open flag makes this seat
        /// stranger-facing, and a populated allowlist cannot buy that back.
        ///
        /// ⛔ THE PRE-#923 FORM WAS `!allowlist_populated() && open_surface_configured()`, AND IT WAS
        /// CORRECT THEN. The fence really did return `NotAllowlisted` ahead of both open surfaces, so
        /// a seat that named buyers was reachable by exactly those buyers. #923 deleted that
        /// precedence and this predicate's premise with it. Left alone it under-reported a genuinely
        /// stranger-facing seat as advisory across engine-floor, containment and home-permission
        /// severity — and `doctor` is also the boot readiness gate, so the seat would have booted
        /// with no containment and no blocking finding.
        ///
        /// ⛔ THE ADMISSION RULE IS ENCODED TWICE — here, and in
        /// `maxplayer_core::seller_node::run::classify_offer` — WITH NOTHING BINDING THEM. That is
        /// the root defect this predicate keeps paying: one moved, the other did not, and no test
        /// spanned the two. A single source of truth is NOT reachable from this crate today —
        /// `classify_offer` is a private fn inside a `wallet`-gated module, and that feature
        /// structure is #133's to change — so this stays a hand-kept mirror. Change one, change
        /// the other.
        pub(super) fn serves_strangers(self) -> bool {
            // Coincides with `open_surface_configured()` since #923, and that is the finding, not a
            // redundancy: the gap between "asked for" and "fires" was the allowlist's veto, and the
            // veto is gone. Kept as its own name because the severity consumers ask THIS question.
            self.open_surface_configured()
        }

        /// Whether an open surface is SET, regardless of whether the allowlist lets it fire. This
        /// is the "did the operator ask for this" question, and it is deliberately NOT the same as
        /// [`Self::serves_strangers`] — the gap between the two is exactly what makes a knob inert,
        /// which is a finding to report rather than a state to silently normalise away.
        pub(super) fn open_surface_configured(self) -> bool {
            self.open_pool || self.open_targeted
        }

        /// How a stranger reaches the seat, for the operator-facing finding. The two surfaces have
        /// different remedies, so a seat exposed only by targeted offers must not be told to turn
        /// off open-pool claiming — a knob it never turned on.
        /// ⛔ NO `named_buyers` SHORT-CIRCUIT. It used to return "is reachable only by the buyers it
        /// named" whenever a buyer was listed, which was right while the allowlist fenced both
        /// surfaces. Since #923 a listed buyer sits ALONGSIDE any open route, so that early return
        /// would have printed "SERVING STRANGERS UNCONTAINED (this seat is reachable only by the
        /// buyers it named)" — a sentence that contradicts itself inside one parenthesis.
        fn stranger_surface(self) -> &'static str {
            match (self.open_pool, self.open_targeted) {
                (true, true) => "claims OPEN-POOL jobs and accepts targeted offers from unnamed buyers",
                (true, false) => "claims OPEN-POOL jobs",
                (false, true) => "accepts targeted offers from buyers it has not named",
                (false, false) => "is reachable only by the buyers it named",
            }
        }
    }

    /// The one workspace-wide route list, defined in `maxplayer-core::home`.
    ///
    /// ⛔ NOT A LOCAL COPY, AND THE PREVIOUS LOCAL CONSTANT IS WHY. It had ALREADY drifted from the
    /// two spellings in `seller_node::run` — while asserting, in its own doc comment, that a copy
    /// that drifts is undetectable. It lives in `home` because the dependency runs one way
    /// (`maxplayer` -> `maxplayer-core`), so a constant here can never be reached from `run.rs`.
    use maxplayer_core::home::ROUTES_BACK_IN as ROUTES_IN;
    use maxplayer_core::home::USABLE_BUYER_ENTRY;

    /// Can ANY offer reach this seat, and does every knob the operator set still do something?
    ///
    /// ⛔ THE CASE THIS EXISTS FOR IS SILENT AND LOOKS HEALTHY. A seat that names no buyers and opens
    /// neither surface parses, boots, connects, advertises, and passes every containment check in
    /// this file trivially — because nothing ever arrives to be contained. It simply never claims a
    /// job again. That is the state an already-deployed seller with no allowlist upgrades INTO, since
    /// an empty `accept_offers_only_from` used to mean accept-all on the targeted surface.
    ///
    /// ⛔ THERE IS NO LONGER A SECOND, INERT-KNOB FINDING, AND ITS REMOVAL IS #923. This check used
    /// to WARN that an open-surface flag beside a populated allowlist could not fire, because the
    /// fence returned ahead of both surfaces. The three controls are now additive: the list admits
    /// the buyers it names and each open flag adds its own public route, so that combination is
    /// exactly what the operator asked for and there is no inert state left to report. Warning about
    /// it now would tell an operator their open route is closed while strangers are being admitted
    /// through it — the most dangerous direction this check can be wrong in.
    ///
    /// ⛔ ADVISORY THROUGHOUT: THIS NEVER BLOCKS BOOT. A seat with no way in sells nothing, which is
    /// a thing to say loudly and not a reason to refuse to start — the documented first run writes
    /// an empty allowlist with both flags false, so failing here would refuse the boot we document
    /// and turn our own shipped `restart: unless-stopped` compose into a restart loop.
    /// ⇒ **THE COST OF THAT DOWNGRADE IS THAT THIS TEXT IS NOW THE ONLY THING TELLING AN OPERATOR
    /// HOW TO BECOME REACHABLE.** It names all three routes in, and an incomplete list is the whole
    /// failure mode of the downgrade — which is why the routes live in one shared constant rather
    /// than being spelled at each site, where one copy drifts and nothing detects it.
    pub(super) fn check_seat_reachability(exposure: SeatExposure) -> Check {
        const REACHABILITY_CHECK: &str = "seat reachability";
        if exposure.is_unreachable() {
            // Two ways to reach here and they need different remedies: an operator who named
            // nobody has to pick a route, an operator whose entries are all malformed already
            // picked one and needs to know it does not work.
            if exposure.allowlist_populated() {
                return Check::warn(
                    REACHABILITY_CHECK,
                    format!(
                        "this seat can claim NOTHING: all {} entr(y/ies) in \
                         `accept_offers_only_from` are unusable, so the list admits nobody, and \
                         neither open route is on — so no offer can reach this seat at all",
                        exposure.unusable_buyers
                    ),
                    USABLE_BUYER_ENTRY.to_owned()
                        + ". Correct the entries, or remove them and instead "
                        + ROUTES_IN,
                );
            }
            return Check::warn(
                REACHABILITY_CHECK,
                "this seat can claim NOTHING: it names no buyers, does not accept targeted offers \
                 from unnamed buyers, and does not claim the open pool"
                    .to_owned(),
                ROUTES_IN,
            );
        }
        // #923: state the routes that are IN EFFECT, never a precedence between them. Each clause
        // below is one admission control that can actually admit somebody, and they compose.
        Check::pass(
            REACHABILITY_CHECK,
            match (exposure.named_buyers, exposure.open_surface_configured()) {
                // No usable entry, and still reachable ⇒ an open route is carrying the seat.
                (0, _) => format!("reachable: this seat {}", exposure.stranger_surface()),
                (n, false) => format!("reachable: {n} named buyer(s), and no open route"),
                // The additive case. Reported as a PASS with BOTH routes named, because the flag
                // beside a list is no longer inert — it admits strangers, and saying so is the
                // whole point of the check.
                (n, true) => format!(
                    "reachable: {n} named buyer(s), and additionally this seat {}",
                    exposure.stranger_surface()
                ),
            },
        )
    }

    /// Containment, for a seat strangers can reach — which means executing code they posted.
    /// `check_sandbox_launcher` above answers "does the launcher resolve", a property one layer out
    /// from this one: bubblewrap resolves on Ubuntu 24.04 and then fails at spawn on the AppArmor
    /// unprivileged-userns restriction, so a resolvable launcher confined nothing on a live seat
    /// (#451). This runs it and reads what it did.
    ///
    /// A seat reachable ONLY by buyers its operator named gets the same probe reported as a WARN: it
    /// runs work from counterparties it chose, which is a genuinely different exposure. ⛔That
    /// softening is earned by the ALLOWLIST, never by the absence of open-pool claiming — a seat with
    /// `accept_open_targeted` runs stranger-written task text through the targeted surface and is
    /// treated exactly like an open-pool seat here.
    /// WHY this seat is not stranger-facing, and what would change that — a different sentence for
    /// each way of being closed.
    ///
    /// ⛔ THE SINGLE SENTENCE THIS REPLACES WAS FALSE FOR TWO OF THE THREE STATES. It said the seat
    /// was "reachable only by buyers it named", which is wrong for a seat that named NOBODY (nothing
    /// reaches it at all) and for one whose every entry is unusable (it admits nobody while the
    /// fence still shuts both surfaces). It also promised that opening either flag turns this
    /// finding into a FAIL — untrue while a populated allowlist fences them, which is the very
    /// state the reachability check reports as INERT two checks later.
    /// ⇒ A LATER WARN DOES NOT MAKE AN EARLIER DIAGNOSIS TRUE. Each state gets its own remedy.
    fn not_stranger_facing_remedy(exposure: SeatExposure) -> String {
        // ⛔ REACHED ONLY WHEN BOTH OPEN ROUTES ARE OFF (#923). `serves_strangers()` is now exactly
        // "either open flag is set", so an allowlist no longer softens anything by itself — what
        // softens this finding is that NO public route is on. Every branch below must say that, and
        // none may credit the list for it.
        if exposure.named_buyers > 0 {
            return "advisory because BOTH open routes are off, so every job this seat runs comes \
                    from a buyer its operator listed in `accept_offers_only_from`. The softening is \
                    bought by the routes being CLOSED, never by the list: since #923 the list admits \
                    the buyers it names and vetoes nothing, so setting `claim_open_pool` or \
                    `accept_open_targeted` makes this seat stranger-facing and turns this finding \
                    into a FAIL - with the list still in place. Configure a working [sandbox] \
                    launcher before you open either route"
                .to_owned();
        }
        if exposure.allowlist_populated() {
            return "advisory only because nothing can reach this seat at all: every \
                    `accept_offers_only_from` entry is unusable, so the list admits nobody, and \
                    neither open route is on. This is not a safe steady state - the seat sells \
                    nothing. Correcting those entries keeps it advisory (it becomes reachable by the \
                    buyers you named, and by nobody else while both routes stay off); turning on \
                    either open route makes it stranger-facing and turns this finding into a FAIL, \
                    whatever the list holds. Configure a working [sandbox] launcher first"
                .to_owned();
        }
        format!(
            "advisory only because this seat can claim NOTHING as configured - it names no buyers \
             and neither open surface is on, so no job reaches this box and there is nothing to \
             contain. Naming buyers keeps this advisory; opening either surface makes it \
             stranger-facing and turns this finding into a FAIL. Configure a working [sandbox] \
             launcher before you open one. To become reachable at all: {ROUTES_IN}"
        )
    }

    pub(super) fn check_sandbox_containment(
        sandbox: Option<SandboxConfig>,
        home_root: std::path::PathBuf,
        exposure: SeatExposure,
        unsafe_override: bool,
    ) -> Check {
        check_sandbox_containment_with_model(
            sandbox,
            home_root,
            exposure,
            unsafe_override,
            ContainmentModel::assumed_for_platform(),
        )
    }

    pub(super) fn check_sandbox_containment_with_model(
        sandbox: Option<SandboxConfig>,
        home_root: std::path::PathBuf,
        exposure: SeatExposure,
        unsafe_override: bool,
        model: ContainmentModel,
    ) -> Check {
        let policy = match SandboxPolicy::from_config(sandbox.as_ref()) {
            Ok(policy) => policy,
            Err(error) => {
                return Check::fail(
                    CONTAINMENT_CHECK,
                    format!("[sandbox] does not resolve into an executor: {error}"),
                    "fix the [sandbox] section so the containment probe has an executor to measure",
                )
            }
        };
        let containment = crate::sandbox_probe::probe_containment(&policy, &home_root);

        if !exposure.serves_strangers() {
            return match containment {
                Containment::Contained => Check::pass(
                    CONTAINMENT_CHECK,
                    format!(
                        "launcher confines: a file outside the workdir was refused, the workdir was writable ({})",
                        model.guarantee_clause()
                    ),
                ),
                // The DETAIL states only the property this branch actually establishes; WHY the
                // seat is stranger-free, and what would change that, differ per state and live in
                // the hint. The old single sentence claimed "reachable only by buyers it named",
                // which is false for a seat that named nobody and for one whose entries match
                // nobody — and a later WARN elsewhere does not make an earlier diagnosis true.
                other => Check::warn(
                    CONTAINMENT_CHECK,
                    format!("not reachable by strangers, so advisory — {}", other.detail()),
                    not_stranger_facing_remedy(exposure),
                ),
            };
        }

        if unsafe_override {
            return Check::warn(
                CONTAINMENT_CHECK,
                match containment {
                    Containment::Contained => format!(
                        "--unsafe-no-sandbox passed, though the launcher does confine ({})",
                        model.guarantee_clause()
                    ),
                    ref other => format!(
                        "--unsafe-no-sandbox passed: SERVING STRANGERS UNCONTAINED (this seat {}) — {}",
                        exposure.stranger_surface(),
                        other.detail()
                    ),
                },
                "remove --unsafe-no-sandbox and configure a [sandbox] launcher that passes the probe",
            );
        }

        match crate::sandbox_probe::open_pool_admission(true, &containment, false) {
            Ok(()) => Check::pass(
                CONTAINMENT_CHECK,
                format!(
                    "launcher confines: a file outside the workdir was refused, the workdir was writable ({})",
                    model.guarantee_clause()
                ),
            ),
            Err(detail) => Check::fail(
                CONTAINMENT_CHECK,
                format!(
                    "this seat {} — arbitrary code from strangers — and {detail}",
                    exposure.stranger_surface()
                ),
                "configure a [sandbox] launcher that passes `maxplayer sandbox-probe` — the only one of these that adds containment. Closing ONE open surface while the other stays open does not reduce the exposure, it only silences the surface you closed. ⛔ Since #923 listing buyers in `accept_offers_only_from` does NOT narrow who runs code here: the list admits the buyers it names and vetoes nothing, so an open route keeps admitting strangers beside it. To actually narrow who runs code, turn BOTH `accept_open_targeted` and `claim_open_pool` off and let the list carry the seat. `--unsafe-no-sandbox` accepts the exposure deliberately",
            ),
        }
    }

    /// The home and wallet CONTAINERS must be owner-only on disk. On a shared host, seller state — the
    /// key, mint proofs, config, job workdirs — IS the wallet, so a group/world-accessible dir lets any
    /// local user read money-bearing material (#473). `home::bootstrap` now chmods both `0700` at
    /// creation, so this check is the VERIFICATION half of that pairing: it catches a dir that drifted
    /// open AFTER bootstrap (an external chmod, a restored backup, a pre-#473 seat that never
    /// re-bootstrapped) rather than trusting the enforcement to be the only guard.
    ///
    /// Access-exposure is orthogonal to transaction value — testnut vs real changes nothing about who
    /// can read the key — so this never consults the mint. A too-open dir is a WARN for a seat only its
    /// named buyers can reach (single-user boxes are common, and there the exposure is nil) and a FAIL
    /// for one strangers can reach, whose higher exposure warrants the stricter posture. A no-op PASS
    /// where there is no POSIX mode to read (non-unix): the `too_open` list simply stays empty.
    pub(super) const HELD_SAGAS_CHECK: &str = "wallet held sagas";

    /// Review r3 L2: the held sagas the last wallet pass recorded, as `maxplayer wallet reconcile`
    /// reports them (count, saga ids, remediation). `None` when there are none. Never a FAIL: payments
    /// continue past a held saga, so it must not block a seller boot.
    pub(super) fn held_sagas_check(
        held: Result<
            Vec<maxplayer_core::payment_wallet::HeldSwap>,
            maxplayer_core::wallet_ops::WalletOpsError,
        >,
    ) -> Option<Check> {
        match held {
            Ok(held) if held.is_empty() => None,
            Ok(held) => {
                let ids: Vec<String> = held
                    .iter()
                    .map(|held| format!("{} {} at {}", held.kind, held.saga_id, held.mint_url))
                    .collect();
                let swaps = held.iter().filter(|held| held.kind == "swap").count();
                // Review r4 L4: a refused send/melt stops payments on its mint; say so up front.
                let refusing: Vec<&str> = held
                    .iter()
                    .filter(|held| held.blocks_payments)
                    .map(|held| held.mint_url.as_str())
                    .collect();
                let refused = if refusing.is_empty() {
                    String::new()
                } else {
                    format!("; payments refused at {}", refusing.join(", "))
                };
                Some(Check::warn(
                    HELD_SAGAS_CHECK,
                    format!(
                        "swap_held={swaps} send_held={} ({}){refused}",
                        held.len() - swaps,
                        ids.join("; ")
                    ),
                    held.iter()
                        .map(|held| held.remediation())
                        .collect::<Vec<_>>()
                        .join(" | "),
                ))
            }
            Err(error) => Some(Check::warn(
                HELD_SAGAS_CHECK,
                format!("could not read the held-saga record: {error}"),
                "run `maxplayer wallet reconcile` to see what the wallet keeps",
            )),
        }
    }

    pub(super) fn check_home_permissions(
        home_root: std::path::PathBuf,
        wallet_dir: std::path::PathBuf,
        serves_strangers: bool,
    ) -> Check {
        let mut too_open: Vec<String> = Vec::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for dir in [&home_root, &wallet_dir] {
                let metadata = match std::fs::metadata(dir) {
                    Ok(metadata) => metadata,
                    Err(error) => {
                        return Check::warn(
                            HOME_PERMS_CHECK,
                            format!("could not read {} permissions: {error}", dir.display()),
                            "check the seat home exists and is readable",
                        );
                    }
                };
                let mode = metadata.permissions().mode() & 0o777;
                if mode & 0o077 != 0 {
                    too_open.push(format!("{} ({mode:#o})", dir.display()));
                }
            }
        }
        #[cfg(not(unix))]
        {
            let _ = (&home_root, &wallet_dir);
        }

        if too_open.is_empty() {
            return Check::pass(HOME_PERMS_CHECK, "home and wallet are owner-only (0700)");
        }
        let detail = format!(
            "group/world-accessible: {} — another local user on this host can read this seat's key and wallet",
            too_open.join(", ")
        );
        let hint = "chmod 0700 the seat home and wallet/ (maxplayer re-tightens them on the next boot); on a shared host also set UMask=0077 on the service unit so harness state the binary does not own is owner-only too";
        if serves_strangers {
            Check::fail(HOME_PERMS_CHECK, detail, hint)
        } else {
            Check::warn(HOME_PERMS_CHECK, detail, hint)
        }
    }

    /// The configured harness's credential directory, for loose permissions. Sibling of
    /// [`check_home_permissions`]: same unix-guard / metadata-error-is-warn / empty-`too_open`-is-pass
    /// shape, but a different directory and a different finding.
    ///
    /// Since #689 the seller quickstart tells operators the harness credential lives inside the cage
    /// and is readable by whatever the agent can read. That names it in the threat model; this check
    /// is the inspection half that was missing (#715). It does not change permissions, widen or
    /// narrow the sandbox, or revisit #689's conclusion that a subscription credential cannot be
    /// excluded from the cage.
    ///
    /// Resolution is [`seller_agents::harness_credential_dirs`] over the same registry boot uses.
    /// An unlabelled `--agent-argv` hatch and any non-built-in label cannot be resolved: the check
    /// SAYS so and inspects nothing. Guessing a default harness's directory (or sniffing argv) would
    /// inspect the wrong path and pass — worse than no check.
    ///
    /// **Mask (0o022, not 0o077).** The home/wallet check flags any group/other access because those
    /// directories contain the key and proofs — a read is money-bearing. The harness credential FILE
    /// is already owner-only on a measured seat; group-read of the directory lists names, it does not
    /// leak the secret. The finding is group/other WRITABILITY of the directory and of `settings.json`,
    /// which STEERS the harness: write access is a configuration-injection surface, not merely an
    /// information leak. Flagging 0o077 would warn on a typical 0755 directory that is not that threat.
    ///
    /// **Always Warn, never Fail.** Open-pool vs targeted is about stranger code inside the cage
    /// reading the credential (#689) — a different axis from local group-write. Group-write is inert
    /// on a single-account host (the group has no other members) and only becomes a problem if the
    /// host grows a second account. Failing boot for a measured 0775 `~/.claude` would alarm an
    /// operator who is not currently exposed. Copy must not imply the seat is compromised.
    pub(super) fn check_harness_credential_permissions(
        seller: Option<SellerConfig>,
        presets: BTreeMap<String, AgentPresetConfig>,
        user_home: Option<std::path::PathBuf>,
        host: AdapterHost,
    ) -> Check {
        let Some(seller) = seller else {
            // The agent preset check already WARNs on this exact condition from the same config. A
            // second warning adds no information and gives the operator two lines to chase for one
            // cause, so this reports what it is: nothing to inspect (#1015).
            return Check::skip(
                HARNESS_CREDS_CHECK,
                "no [seller] section configured — no harness, so no credential directory to inspect",
                "run `maxplayer seller serve --agent <claude|cursor|codex> --rate-sats <n>` once to configure a harness; the agent preset check reports this same cause",
            );
        };
        // ⛔ RESOLVE WITH THE CALLER'S `host`, NEVER A HARDCODED `AdapterHost::Host` (#1015).
        //
        // This check and `check_agent_registry` are documented to be the same resolve on the same
        // config, and they must therefore be the same resolve INPUTS. Hardcoding `Host` here while
        // `build_checks` derived `AdapterHost::for_sandbox` for the preset check is what made doctor
        // contradict itself in a single run: on a `mode = "docker"` seat the preset check resolved
        // `Container` (argv0 kept bare for the image's PATH, host PATH never consulted) and PASSed,
        // while this one resolved `Host`, found no adapter on the host PATH — correctly, the adapters
        // are baked into the sandbox image, not installed host-side — and WARNed "harness registry
        // did not resolve", pointing the operator at the check that had just passed. Every docker
        // seat hit it, including fully working ones.
        //
        // Passing `host` through fixes the contradiction. It does NOT make host-side inspection
        // meaningful under docker — see the `Container` arm below, which is why threading the
        // parameter is only half the fix.
        let resolved = match seller_agents::resolve(&seller, &presets, host) {
            Ok(resolved) => resolved,
            Err(error) => {
                // Same inputs as the preset check now, so this arm means the preset check FAILed too
                // and has already told the operator what to repair. Carry the real resolver error
                // instead of a cross-reference: a reader of this line learns the cause here, and the
                // remedy never again names a check that passed.
                return Check::skip(
                    HARNESS_CREDS_CHECK,
                    format!(
                        "harness registry did not resolve ({error}) — no harness, so nothing was inspected"
                    ),
                    "set [seller] agents = [\"claude\", …] (or agent_command) and install the harness adapter; doctor will not guess a harness credential path",
                );
            }
        };
        // Docker seats: the host credential directory is NOT the surface in use, so do not measure it.
        //
        // Under `[sandbox] mode = "docker"` the job container inherits nothing from the host —
        // docs/SELLER-QUICKSTART.md §"An environment credential does not cross the container
        // boundary" — and the harness reaches its model through the daemon's OWN environment or the
        // #647 credential proxy. `$HOME/.claude` on the host may be stale, may belong to a different
        // account than the daemon's service user, or may not exist at all on a seat that has never
        // run a harness outside the cage; none of those facts say anything about the credential the
        // jobs actually use.
        //
        // So the modes diverge HERE, after a resolve that is now identical in both:
        //   - `Host`      — the adapter runs on this machine, `$HOME/<dir>` IS the credential it
        //                   reads, and group/other write on it steers a real harness. Inspect it.
        //   - `Container` — the adapter runs in the image. There is no host path whose permissions
        //                   bear on the job's credential. Report that and inspect nothing.
        //
        // ⛔ Do not "improve" this into a PASS, and do not fall through to the host inspection to get
        // a green line. A PASS here would claim a docker seat's harness credential was measured and
        // found sound on the strength of a directory the container cannot read — #715's
        // inspected-the-wrong-directory-and-passed defect, arrived at from the container side.
        if matches!(host, AdapterHost::Container) {
            return Check::skip(
                HARNESS_CREDS_CHECK,
                format!(
                    "[sandbox] mode = \"docker\": {} run inside the sandbox image, which inherits no host credential — \
                     host $HOME credential directories are not the surface in use, so none were inspected. \
                     This check reports on host directory permissions ONLY; it makes no statement about the \
                     credential these jobs actually use (daemon environment / credential proxy), and it does \
                     not inspect the host files [sandbox.codex_chatgpt] or [[sandbox.file_credentials]] read \
                     when those are configured",
                    describe_registry(&resolved.registry)
                ),
                "a docker seat's model credential comes from the daemon's own environment or the credential proxy — see \"An environment credential does not cross the container boundary\" in docs/SELLER-QUICKSTART.md",
            );
        }
        let Some(user_home) = user_home else {
            return Check::skip(
                HARNESS_CREDS_CHECK,
                "HOME is unset — cannot resolve a harness credential directory, so none was inspected",
                "set HOME so doctor can inspect $HOME/.claude (or .cursor / .codex); doctor will not guess a path",
            );
        };

        let mut unresolvable: Vec<String> = Vec::new();
        // Grouped BY HARNESS, because that is where the bound belongs. A harness with several known
        // locations (cursor) cannot treat an absent candidate as a finding on its own — only the
        // operator's actual build decides which of them exists, so warning on the other would fire on
        // every correctly configured cursor seat. But a harness with NONE of its locations present is
        // a finding whether it has one candidate or five: that is a seat that never linked an account.
        //
        // ⛔ DO NOT FLATTEN THIS BACK INTO A PER-PATH "missing is fine" FLAG. Per-path, a cursor seat
        // with no credential directory anywhere PASSES having inspected nothing — the same defect this
        // check was widened to fix, inverted. Inspecting the wrong directory and passing is bad;
        // inspecting nothing and passing is worse, because there is no path in the output to doubt.
        let mut groups: Vec<(String, Vec<std::path::PathBuf>)> = Vec::new();
        for agent in resolved.registry.entries() {
            let dirs = seller_agents::harness_credential_dirs(agent, &user_home);
            if dirs.is_empty() {
                match &agent.name {
                    None => unresolvable
                        .push("raw --agent-argv hatch (no preset label)".to_owned()),
                    Some(name) => unresolvable
                        .push(format!("harness {name} (no known credential directory)")),
                }
                continue;
            }
            let label = match &agent.name {
                Some(name) => name.clone(),
                None => "harness".to_owned(),
            };
            groups.push((label, dirs));
        }
        if groups.is_empty() && unresolvable.is_empty() {
            return Check::skip(
                HARNESS_CREDS_CHECK,
                "no harness to inspect — cannot resolve a credential directory, so none was inspected",
                "doctor will not guess a harness credential path",
            );
        }

        let mut too_open: Vec<String> = Vec::new();
        // Harnesses with no credential directory at ANY of their known locations, and the paths that
        // really were stat-ed. `inspected` is what the PASS line may name: naming a path that does not
        // exist is how this check previously claimed to have looked at something it had not.
        let mut unlinked: Vec<String> = Vec::new();
        let mut inspected: Vec<std::path::PathBuf> = Vec::new();
        #[cfg(unix)]
        {
            use std::io::ErrorKind;
            use std::os::unix::fs::PermissionsExt;

            let consider = |path: &Path, missing_ok: bool, too_open: &mut Vec<String>| -> Option<Check> {
                let metadata = match std::fs::metadata(path) {
                    Ok(metadata) => metadata,
                    Err(error) if missing_ok && error.kind() == ErrorKind::NotFound => {
                        return None;
                    }
                    Err(error) => {
                        return Some(Check::warn(
                            HARNESS_CREDS_CHECK,
                            format!("could not read {} permissions: {error}", path.display()),
                            "check the harness credential path exists and is readable",
                        ));
                    }
                };
                let mode = metadata.permissions().mode() & 0o777;
                // Group/other WRITE only. See the check's doc comment for why not 0o077.
                if mode & 0o022 != 0 {
                    too_open.push(format!("{} ({mode:#o})", path.display()));
                }
                None
            };

            for (label, dirs) in &groups {
                let mut present = 0usize;
                for dir in dirs {
                    // Existence is read HERE rather than through `consider`, because absence is only
                    // a finding once the WHOLE GROUP is absent — `consider` judges one path.
                    match std::fs::metadata(dir) {
                        Err(error) if error.kind() == ErrorKind::NotFound => continue,
                        Err(error) => {
                            return Check::warn(
                                HARNESS_CREDS_CHECK,
                                format!("could not read {} permissions: {error}", dir.display()),
                                "check the harness credential path exists and is readable",
                            );
                        }
                        Ok(_) => present += 1,
                    }
                    inspected.push(dir.clone());
                    if let Some(check) = consider(dir, false, &mut too_open) {
                        return check;
                    }
                // settings.json STEERS the harness when present; absence is not a permissions
                // problem (the file is optional) so NotFound is skipped, never a silent skip of
                // a metadata error on a file that does exist.
                    if let Some(check) = consider(&dir.join("settings.json"), true, &mut too_open) {
                        return check;
                    }
                }
                if present == 0 {
                    unlinked.push(format!(
                        "{label} ({})",
                        dirs.iter()
                            .map(|dir| dir.display().to_string())
                            .collect::<Vec<_>>()
                            .join(" or ")
                    ));
                }
            }
        }
        #[cfg(not(unix))]
        {
            let _ = &groups;
        }

        if too_open.is_empty() && unresolvable.is_empty() && unlinked.is_empty() {
            return Check::pass(
                HARNESS_CREDS_CHECK,
                format!(
                    "not group/world-writable: {}",
                    inspected
                        .iter()
                        .map(|path| path.display().to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            );
        }
        if too_open.is_empty() && unresolvable.is_empty() {
            return Check::warn(
                HARNESS_CREDS_CHECK,
                format!(
                    "no credential directory exists for {} — that harness is not linked to an account, so the pre-advertise probe will fail and the seat will not advertise",
                    unlinked.join(", ")
                ),
                "link the account as the seller service user, then re-run doctor — see \"Link your model account\" in docs/SELLER-QUICKSTART.md",
            );
        }
        if too_open.is_empty() {
            // Unresolvable labels alone are not a finding — nothing was measured and nothing is
            // wrong, which is a skip (#1015). But an unlinked harness IS a finding (the pre-advertise
            // probe will fail on it), so a set carrying one stays a WARN and keeps its remedy; only
            // the unresolvable note rides along. Downgrading that to a skip would bury a real
            // finding behind a not-applicable label — the inverse of the defect this issue is about.
            if unlinked.is_empty() {
                return Check::skip(
                    HARNESS_CREDS_CHECK,
                    format!(
                        "cannot resolve a credential directory for {} — not inspected (doctor will not guess a path)",
                        unresolvable.join(", ")
                    ),
                    "use a named preset (claude|cursor|codex) to inspect that harness's credential directory; a raw --agent-argv hatch and unknown labels have no known path",
                );
            }
            return Check::warn(
                HARNESS_CREDS_CHECK,
                format!(
                    "no credential directory exists for {} — that harness is not linked to an account, so the pre-advertise probe will fail and the seat will not advertise; also cannot resolve a credential directory for {} — not inspected (doctor will not guess a path)",
                    unlinked.join(", "),
                    unresolvable.join(", ")
                ),
                "link the account as the seller service user, then re-run doctor — see \"Link your model account\" in docs/SELLER-QUICKSTART.md",
            );
        }
        let mut detail = format!(
            "group/world-writable: {} — another local account in this group could write harness settings (configuration injection, not just an information leak). On a single-account host this is inert; it stops being inert if this host grows a second account",
            too_open.join(", ")
        );
        if !unresolvable.is_empty() {
            detail.push_str(&format!(
                "; also cannot resolve a credential directory for {} — not inspected (doctor will not guess a path)",
                unresolvable.join(", ")
            ));
        }
        if !unlinked.is_empty() {
            detail.push_str(&format!(
                "; also no credential directory exists for {} — that harness is not linked to an account",
                unlinked.join(", ")
            ));
        }
        Check::warn(
            HARNESS_CREDS_CHECK,
            detail,
            "chmod go-w the named path(s); doctor reports, it does not change permissions",
        )
    }

    fn build_runtime() -> Result<tokio::runtime::Runtime, String> {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| format!("tokio runtime: {error}"))
    }

    /// True when `argv0` names a runnable program: an existing file path, or a bare name found on
    /// PATH. Mirrors how the seller daemon would launch it.
    pub(super) fn argv0_resolvable(argv0: &str) -> bool {
        if argv0.is_empty() {
            return false;
        }
        if Path::new(argv0).is_file() {
            return true;
        }
        let Some(path) = std::env::var_os("PATH") else {
            return false;
        };
        std::env::split_paths(&path).any(|dir| dir.join(argv0).is_file())
    }
}

/// Help that was asked for goes to stdout and succeeds. Feature-independent: `doctor --help` works
/// on every build, before any home bootstrap or check runs.
fn write_usage(out: &mut dyn Write) {
    let _ = writeln!(
        out,
        "Usage:\n  maxplayer doctor [--home <dir>] [--offline]   # seller environment self-check (nix — optional, never FAILs, credential helper, seller key, relay, mint, agent, sandbox, home permissions, harness credential permissions, maxplayer version, maxplayer-mint version, running daemons; --offline skips the GitHub latest-release check of the maxplayer version row)\n\nExit codes: 0 all checks passed, 1 a blocking check FAILed\n{}",
        crate::skill::docs_pointer_line()
    );
}

/// The lines `maxplayer doctor` prints before the first check: what this is, which home it read,
/// and where the documentation lives. Pure, so the pointer is testable without a relay, a mint or
/// a network — the report itself needs all three. An operator reads doctor output when something
/// is wrong, which is exactly when the route to the guides matters and, before this, was absent.
#[cfg(feature = "wallet")]
fn report_preamble(home_root: &std::path::Path) -> String {
    format!(
        "maxplayer doctor — seller environment self-check (home={})\n{}\n",
        home_root.display(),
        crate::skill::docs_pointer_line()
    )
}

/// Entry from `cli::run` for `maxplayer doctor`.
///
/// Honors `--home <dir>` (mirroring `maxplayer seller`) so an operator can diagnose a specific seat,
/// and REFUSES any other argument rather than silently dropping it — a discarded flag produced a
/// confident report about the wrong home, which is worse than an error (issue #216).
pub fn run(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    // #570: a sole `--help` prints usage to STDOUT and exits 0 on every build, before any home
    // bootstrap or check runs.
    if crate::cli::is_help_request(args) {
        write_usage(out);
        return SUCCESS;
    }

    #[cfg(not(feature = "wallet"))]
    {
        let _ = out;
        let _ = args;
        let _ = writeln!(
            err,
            "maxplayer doctor requires the wallet feature (rebuild with default features)"
        );
        return FAILURE;
    }

    #[cfg(feature = "wallet")]
    {
        // `--offline` skips the one check that asks a third party (GitHub's latest release, for the
        // maxplayer version row). Taken out before the strict `--home` parse below.
        let offline = args.iter().any(|a| a == "--offline");
        DOCTOR_OFFLINE.store(offline, std::sync::atomic::Ordering::Relaxed);
        let args: Vec<String> = args.iter().filter(|a| *a != "--offline").cloned().collect();
        let args = args.as_slice();
        let home_override = match parse_doctor_args(args) {
            Ok(home_override) => home_override,
            Err(message) => {
                let _ = writeln!(err, "maxplayer doctor: {message}");
                return FAILURE;
            }
        };
        run_doctor(home_override, out, err)
    }
}

/// `maxplayer doctor --offline`: skip the GitHub latest-release check of the maxplayer version row.
#[cfg(feature = "wallet")]
static DOCTOR_OFFLINE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Parse `maxplayer doctor`'s argv (everything after the `doctor` subcommand). The only accepted
/// argument is `--home <dir>`; anything else is refused so the operator is told to use `--home` or
/// `MAXPLAYER_HOME` rather than being silently answered about the default home (issue #216). Mirrors the
/// `--home` parse in `sell.rs`.
#[cfg(feature = "wallet")]
fn parse_doctor_args(args: &[String]) -> Result<Option<std::path::PathBuf>, String> {
    let mut home: Option<std::path::PathBuf> = None;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--home" => {
                index += 1;
                let value = args
                    .get(index)
                    .ok_or_else(|| "missing value for --home".to_owned())?;
                home = Some(std::path::PathBuf::from(value));
            }
            other => {
                return Err(format!(
                    "unknown doctor option: {other} (doctor accepts only `--home <dir>` and `--offline`; \
                     the home may also be set via MAXPLAYER_HOME)"
                ));
            }
        }
        index += 1;
    }
    Ok(home)
}

/// Build the full check registry from a bootstrapped home. Shared by `maxplayer doctor` and the
/// `maxplayer seller` boot-readiness gate (issue #107) so the two never drift and no check logic is
/// duplicated. The seller key is read once only to probe NIP-42 relay auth; it is NEVER placed in
/// any Check detail.
///
/// This is the GATE's registry. Its nix row is advisory (PASS or WARN; SKIP on a hook-only seat or
/// a seat with a `[sandbox]` section) and never blocks. `maxplayer doctor` reads [`build_report_checks`], which differs only in how
/// it reports nix on a home with no `[seller]`.
// Gate-only (plus tests): `maxplayer doctor` reads `build_report_checks`, so a buyer-only build
// (wallet, no acp) has no caller.
#[cfg(all(feature = "wallet", any(feature = "acp", test)))]
fn build_checks(
    home: &maxplayer_core::home::MaxplayerHome,
    unsafe_no_sandbox: bool,
) -> Vec<Box<dyn FnOnce() -> Check>> {
    build_checks_with_nix_probe(home, unsafe_no_sandbox, real_nix_probe())
}

/// [`build_checks`] with the nix probe injected, so a test can drive the gate's real registry
/// with a missing nix on a box where nix works.
#[cfg(all(feature = "wallet", any(feature = "acp", test)))]
fn build_checks_with_nix_probe(
    home: &maxplayer_core::home::MaxplayerHome,
    unsafe_no_sandbox: bool,
    nix_probe: impl FnOnce() -> Check + 'static,
) -> Vec<Box<dyn FnOnce() -> Check>> {
    build_checks_with_environment(
        home,
        unsafe_no_sandbox,
        environment_checks_for(home, nix_probe),
    )
}

/// A seller seat's nix row, shared by the boot gate and `maxplayer doctor` so the two cannot drift: a
/// SKIP row on a hook-only seat (see [`hook_only_seat`]) and on a seat with a `[sandbox]` section
/// (see [`sandboxed_nix`]), otherwise the probe's own advisory verdict. The probe is not run for
/// either SKIP.
#[cfg(feature = "wallet")]
fn environment_checks_for(
    home: &maxplayer_core::home::MaxplayerHome,
    nix_probe: impl FnOnce() -> Check + 'static,
) -> Vec<Box<dyn FnOnce() -> Check>> {
    if hook_only_seat(home) {
        vec![Box::new(hook_only_nix)]
    } else if home.config.sandbox.is_some() {
        vec![Box::new(sandboxed_nix)]
    } else {
        vec![Box::new(nix_probe)]
    }
}

/// The registry `maxplayer doctor` reports. Buying never uses nix (#723: "every buyer path must
/// never require nix"), so on a home with no `[seller]` section a missing nix is reported as not
/// applicable rather than as a seller's WARN. A home that has a `[seller]` gets exactly the gate's
/// registry, whose nix row is advisory too.
///
/// `nix_probe` is the nix verdict as the boot gate would see it ([`checks::check_nix`] in
/// production). It is a parameter so the doctor path can be tested end to end with a missing nix
/// on any box, including one where nix works.
#[cfg(feature = "wallet")]
fn build_report_checks(
    home: &maxplayer_core::home::MaxplayerHome,
    nix_probe: impl FnOnce() -> Check + 'static,
) -> Vec<Box<dyn FnOnce() -> Check>> {
    // A seller home gets the gate's own nix row (SKIP on a hook-only or sandboxed seat), so the
    // report never calls a box broken that `seller serve` boots on.
    let environment: Vec<Box<dyn FnOnce() -> Check>> = if home.config.seller.is_none() {
        vec![Box::new(move || checks::nix_for_buyer_home(nix_probe()))]
    } else {
        environment_checks_for(home, nix_probe)
    };
    // `doctor` reports; it never boots a seller, so there is nothing here for an unsafe override to
    // waive. The containment check is read at its own severity.
    let mut checks = build_checks_with_environment(home, false, environment);
    // Report-only (never in the seller boot gate): a leftover standalone maxplayer-trade binary.
    checks.push(Box::new(checks::check_obsolete_trade_binary));
    // Report-only: a newer maxplayer release (GitHub; --offline skips it), on every home.
    checks.push(Box::new(checks::check_maxplayer_version));
    // Report-only, local: the installed maxplayer-mint against this maxplayer.
    checks.push(Box::new(checks::check_mint_version));
    // Report-only: a skill this agent recorded as applied has a newer published version (fetches
    // the skill index only when something is recorded; --offline skips it).
    let skills_root = home.root.clone();
    checks.push(Box::new(move || checks::check_skill_versions(&skills_root)));
    // Report-only, local: a buyer or seller daemon on this home still running an older binary.
    let root = home.root.clone();
    checks.push(Box::new(move || checks::check_running_daemons(&root)));
    // Report-only, seller homes: whether the daemon sends error reports on its own (report spec
    // §12.1). Information, never a finding: off is the default.
    if home.config.seller.is_some() {
        let reports = home.config.reports.clone();
        checks.push(Box::new(move || auto_reports_row(&reports)));
    }
    checks
}

/// The `auto update` row: off, on, or on where it cannot work ([`crate::auto_update::unusable`]).
#[cfg(feature = "wallet")]
fn auto_update_row(config: &maxplayer_core::home::MaxplayerConfig) -> Check {
    const NAME: &str = "auto update";
    if !config.auto_update {
        return Check::pass(NAME, "off (`maxplayer update auto on` turns it on)");
    }
    match crate::auto_update::unusable(config) {
        Some((why, fix)) => {
            Check::fail(NAME, format!("auto_update = true cannot work here: {why}"), fix)
        }
        None => Check::pass(
            NAME,
            format!(
                "on (newer {} are installed over this binary; restart a daemon to run them)",
                crate::auto_update::Setting::of(config).releases()
            ),
        ),
    }
}

/// The `auto reports: on|off` row of a seller home's `maxplayer doctor` (report spec §12.1).
#[cfg(feature = "wallet")]
fn auto_reports_row(reports: &maxplayer_core::home::ReportsConfig) -> Check {
    let state = crate::report::auto_state_line(reports);
    if reports.sends_on_error() {
        Check::pass(
            "auto reports",
            format!("{state} (job failures and daemon errors are reported to the maxplayer team)"),
        )
    } else {
        Check::pass(
            "auto reports",
            format!(
                "{state} (`maxplayer report auto on` reports job failures to the maxplayer team)"
            ),
        )
    }
}

/// [`build_checks`] with the environment head supplied by the caller — the one place the rest of
/// the registry is assembled, so the gate and the report cannot drift.
#[cfg(feature = "wallet")]
fn build_checks_with_environment(
    home: &maxplayer_core::home::MaxplayerHome,
    unsafe_no_sandbox: bool,
    environment: Vec<Box<dyn FnOnce() -> Check>>,
) -> Vec<Box<dyn FnOnce() -> Check>> {
    let relay_url = home.config.relay_url.clone();
    let relay_url_for_token_policy = home.config.relay_url.clone();
    let relay_url_for_mints = home.config.relay_url.clone();
    // The delivery remote is what a scoped push token is checked against, so the token-policy row
    // reads it rather than re-deriving one.
    let git_remote_for_token_policy = home
        .config
        .seller
        .as_ref()
        .map(|seller| seller.git_remote.clone());
    let secret = maxplayer_core::home::read_secret_key_hex(home).ok();
    let key_present = maxplayer_core::home::key_file_present(home);
    // The key file of the RESOLVED home, so the key check names what it read (#216/#265).
    let key_path = home.key_path.clone();
    // The seller accept-policy mints (`accepted_mints`) — the list this seller will settle at.
    // `extra_mints` is a BUYER wallet field (see `MaxplayerConfig` in home.rs) and has no place in a
    // seller boot gate, so it is deliberately NOT consulted here.
    let accepted_mints = home.config.accepted_mints.clone();
    let seller = home.config.seller.clone();
    let custom_agents = home.config.agents.clone();
    let seller_for_creds = home.config.seller.clone();
    let custom_agents_for_creds = home.config.agents.clone();
    let telemetry = home.config.telemetry.clone();
    let sandbox = home.config.sandbox.clone();
    let sandbox_for_launcher = sandbox.clone();
    let sandbox_for_creds = sandbox.clone();
    let sandbox_for_image = sandbox.clone();
    let sandbox_for_engine = sandbox.clone();
    let sandbox_for_runsc_sessions = sandbox.clone();
    let sessions_for_runsc = home.config.sessions.clone();
    let sandbox_for_egress = sandbox.clone();
    let sandbox_for_token_policy = sandbox.clone();
    let hook_only = hook_only_seat(home);
    // The probe runs in the seat's OWN home, because that is where a launcher's config points.
    let home_root = home.root.clone();
    // Reaching this box with stranger-written code is what the containment gate is about, and there
    // are TWO surfaces that do it. Both are off by default, so an unconfigured seat is reachable only
    // by the buyers its operator named and every one of these findings stays advisory.
    let exposure = home
        .config
        .seller
        .as_ref()
        .map(|seller| {
            // Usable vs unusable is a REPORTING split and never an admission one. Since #923 no
            // entry fences anybody; an unusable one simply admits nobody, whether or not it can
            // ever match. Counting them apart is what stops a typo reading as a working route.
            let named_buyers = seller
                .accept_offers_only_from
                .iter()
                .filter(|entry| maxplayer_core::home::buyer_pubkey_is_reachable(entry))
                .count();
            checks::SeatExposure {
                open_pool: seller.claim_open_pool,
                open_targeted: seller.accept_open_targeted,
                named_buyers,
                unusable_buyers: seller.accept_offers_only_from.len() - named_buyers,
            }
        })
        .unwrap_or(checks::SeatExposure::CLOSED);
    // Asked of the type, never re-derived from the raw flags here. Since #923 the answer IS the two
    // flags — a populated allowlist admits the buyers it names and vetoes nothing — but it stays a
    // method call so the three severity consumers below cannot drift apart, which is the failure
    // this line was written for and the one #923 made concrete.
    let serves_strangers = exposure.serves_strangers();
    // Home/wallet perms are verified against the SAME resolved home the rest of the gate inspects.
    let perms_home_root = home.root.clone();
    let perms_wallet_dir = home.wallet_dir.clone();
    let held_sagas = maxplayer_core::wallet_ops::held_sagas_blocking(home);
    // Harness credentials live under the operator $HOME, not the seat home. Empty HOME is
    // carried as None — never guessed as a relative `.claude`.
    let user_home = user_home_dir();

    // The advisory nix row heads the ONE registry. The boot gate passes environment_checks_for;
    // `maxplayer doctor` passes the same nix probe, folded to SKIP on a home with no [seller]
    // (build_report_checks). Everything below is shared, never a second list.
    let mut checks: Vec<Box<dyn FnOnce() -> Check>> = environment;
    checks.push(Box::new(checks::check_credential_helper));
    checks.push(Box::new(move || checks::check_seller_key(&key_path, key_present)));
    let secret_for_mints = secret.clone();
    checks.push(Box::new(move || checks::check_relay(relay_url, secret)));
    // What the relay promises about a branch-scoped push token's lifetime. Information under the
    // default `fresh-after-agent` token mode, a boot-blocking gate under `long-lived` — and answered
    // from config alone (no HTTP GET) on a seat with `[sandbox] container_delivery` off.
    checks.push(Box::new(move || {
        checks::check_relay_token_policy(
            relay_url_for_token_policy,
            git_remote_for_token_policy,
            sandbox_for_token_policy,
        )
    }));
    // One aggregate mint check across the accept-policy: "can I settle anywhere?".
    checks.push(Box::new(move || {
        checks::check_mints(accepted_mints, relay_url_for_mints, secret_for_mints)
    }));
    let agent_host = maxplayer_core::agent_presets::AdapterHost::for_sandbox(sandbox.as_ref());
    checks.push(Box::new(move || {
        checks::check_agent_registry(seller, custom_agents, agent_host)
    }));
    checks.push(Box::new(move || checks::check_telemetry(telemetry)));
    // Blocks the boot gate when automatic updates are on but cannot work.
    let auto_update = auto_update_row(&home.config);
    checks.push(Box::new(move || auto_update));
    // The seller boot gate blocks on this (issue #357): a launcher that cannot spawn would let the
    // node advertise and then fail every job. Bypassable, like every check, via --skip-doctor.
    if hook_only {
        // hook-agents §9: no job of ours runs here, so none of the sandbox rows describes a
        // requirement. Reported, not hidden: the seller should know the agent runs uncontained.
        checks.push(Box::new(|| {
            Check::warn(
                "sandbox",
                "hook-only seat: buyer tasks and input files go to your own agent on this host, uncontained",
                "run the hook's agent as a separate user if that matters to you",
            )
        }));
        checks.push(Box::new(move || checks::check_seat_reachability(exposure)));
        checks.push(Box::new(move || {
            checks::check_home_permissions(perms_home_root, perms_wallet_dir, serves_strangers)
        }));
        if let Some(check) = checks::held_sagas_check(held_sagas) {
            checks.push(Box::new(move || check));
        }
        let _ = (sandbox_for_launcher, sandbox_for_creds, sandbox_for_egress, sandbox_for_image,
            sandbox_for_engine, sandbox_for_runsc_sessions, sessions_for_runsc, sandbox, home_root,
            unsafe_no_sandbox, seller_for_creds, custom_agents_for_creds, user_home, agent_host);
        return checks;
    }
    checks.push(Box::new(move || checks::check_sandbox_launcher(sandbox_for_launcher)));
    // #647 P2: the credential proxy contains every KNOWN model-credential variable. What it cannot
    // recognize is an operator-added forward_env var (which may itself be a credential), so this WARNs
    // when one is set. Advisory — never blocks boot; the operator chose to forward it.
    checks.push(Box::new(move || {
        checks::check_sandbox_credential_containment(sandbox_for_creds)
    }));
    // #797: a docker job's network containment is host-side firewall rules, and a seat with them
    // missing is indistinguishable from a contained one FROM INSIDE A JOB. The operator is the only
    // one who can be told, so this WARNs. Advisory — never blocks boot, because turning a working
    // docker seat red on upgrade is a behaviour change, not a doctor's call.
    checks.push(Box::new(move || checks::check_sandbox_egress(sandbox_for_egress)));
    // #792 phase 3: under mode=docker, the image the seat runs jobs in must be present or pullable,
    // or the first awarded job stalls. On absence this prints the exact `docker pull` command. A
    // non-docker policy is a no-op Pass. Placed after the launcher (docker-resolves) check.
    checks.push(Box::new(move || checks::check_sandbox_image(sandbox_for_image)));
    // #796: under mode=docker the Engine's DEFAULT seccomp profile is the only syscall filter standing
    // on a non-gVisor seat — docs/SANDBOXING.md §4 declines to hand-write one on purpose. The io_uring
    // block first ships in Engine 25.0.0, and every Engine from 2019 through 24.x explicitly ALLOWS
    // that family, so an older Engine is a materially weaker posture than the ADR assumes and nothing
    // said so before this check. WARN for a seat only its named buyers reach, FAIL for one strangers
    // reach — the same exposure split check_home_permissions and check_sandbox_containment use.
    checks.push(Box::new(move || {
        checks::check_sandbox_engine_floor(sandbox_for_engine, serves_strangers)
    }));
    // Session jobs §5.6 (bug 2): the seller's own runsc `--overlay2=none` gate, reported here with
    // the daemon.json fix. BLOCKING when docker shows the flag missing and the operator set
    // `[sessions] enabled = true`; WARN when `enabled` is unset (on by default: the seat starts and
    // runs single-turn) or docker cannot be read.
    // Pushed ONLY on a runsc container-delivery seat with sessions on: every other seat's doctor
    // output is exactly main's (no new row, no docker read).
    if maxplayer_core::session::runsc_overlay_gate_applies(
        sandbox_for_runsc_sessions.as_ref(),
        &sessions_for_runsc,
        maxplayer_core::seller_exec::job_identity().0,
    ) {
        checks.push(Box::new(move || {
            checks::check_sandbox_runsc_sessions(sandbox_for_runsc_sessions, sessions_for_runsc)
        }));
    }
    // Blocking for a seat strangers can reach (#451). Placed after the resolve check so that a
    // launcher which is not there reports as the missing file it is, not as a containment failure.
    checks.push(Box::new(move || {
        checks::check_sandbox_containment(sandbox, home_root, exposure, unsafe_no_sandbox)
    }));
    // Who can reach this seat at all. Reported separately from containment because the two answer
    // opposite questions — containment asks how dangerous an incoming job is, this asks whether any
    // can arrive — and a seat with no way in is silently healthy on every other check here.
    checks.push(Box::new(move || checks::check_seat_reachability(exposure)));
    // Verifies the owner-only invariant `home::bootstrap` enforces at creation hasn't drifted (#473):
    // WARN for a seat only its named buyers reach, FAIL for one strangers reach.
    checks.push(Box::new(move || {
        checks::check_home_permissions(perms_home_root, perms_wallet_dir, serves_strangers)
    }));
    // Review r3 L2: sagas the last wallet pass kept. Advisory WARN, only when there are any (or the
    // record cannot be read); every other seat's output is unchanged.
    if let Some(check) = checks::held_sagas_check(held_sagas) {
        checks.push(Box::new(move || check));
    }
    // #715: inspect the configured harness's credential directory. Advisory WARN; never blocks
    // boot (group-write is inert on a single-account host).
    checks.push(Box::new(move || {
        checks::check_harness_credential_permissions(
            seller_for_creds,
            custom_agents_for_creds,
            user_home,
            // The SAME `AdapterHost` the agent preset check resolves with. Both checks are
            // documented to be one resolve on one config; #1015 is what happened when only one of
            // them was told where the adapter runs.
            agent_host,
        )
    }));
    checks
}

/// docs/specs/hook-agents.md §9: every configured `[seller] agents` entry is a `hook` preset, so
/// nothing of ours runs a job on this box — no sandbox, no nix job environment. Those checks are
/// then not applicable (keyed on the resolved roster, not a bypass).
#[cfg(feature = "wallet")]
fn hook_only_seat(home: &maxplayer_core::home::MaxplayerHome) -> bool {
    maxplayer_core::seller_agents::hook_only_home(home)
}

/// The nix row of a hook-only seat, shared by the boot gate and `maxplayer doctor`.
#[cfg(feature = "wallet")]
fn hook_only_nix() -> Check {
    Check::skip("nix", "not applicable", HOOK_ONLY_WHY)
}

#[cfg(feature = "wallet")]
const HOOK_ONLY_WHY: &str =
    "hook-only seat: every agent is the seller's own program behind a hook, so no job runs in an environment of ours";

/// The nix row of a seat with a `[sandbox]` section (docker or launcher mode), shared by the boot
/// gate and `maxplayer doctor`. Every job runs inside the sandbox, so the HOST's nix says nothing
/// about the job environment: the row is a SKIP whether or not the host has nix, and the host
/// probe is not run, as on a hook-only seat. Whether nix works where the jobs run is measured by
/// the seller itself at boot (the seat capability probe, logged as
/// `seller node job environment nix: …`).
#[cfg(feature = "wallet")]
fn sandboxed_nix() -> Check {
    Check::skip("nix", "not applicable", SANDBOXED_NIX_WHY)
}

#[cfg(feature = "wallet")]
const SANDBOXED_NIX_WHY: &str = "jobs run inside [sandbox]; whether nix works there is measured by the seat capability probe at boot";

/// One `maxplayer doctor` row as a bug report carries it (docs/specs/maxplayer-report.md §3).
#[cfg(feature = "wallet")]
pub(crate) struct ReportRow {
    pub check: String,
    /// PASS or SKIP. A WARN is not ok here: triage wants to see it.
    pub ok: bool,
    /// `PASS`, `SKIP`, `WARN` or `FAIL`, as `doctor` prints it.
    pub status: &'static str,
    pub detail: String,
    /// The row's `fix:` hint (or a SKIP's `why:` note), when it has one and did not pass.
    pub hint: Option<String>,
}

/// The rows `maxplayer doctor` prints for `home`, for `maxplayer report`: the same registry, run
/// offline (no GitHub latest-release or skill-index fetch), never the seller boot gate. The seller
/// key is read only by the relay probe, exactly as `doctor` does, and never appears in a row.
#[cfg(feature = "wallet")]
pub(crate) fn report_rows(home: &maxplayer_core::home::MaxplayerHome) -> Vec<ReportRow> {
    DOCTOR_OFFLINE.store(true, std::sync::atomic::Ordering::Relaxed);
    run_checks(build_report_checks(home, real_nix_probe()))
        .into_iter()
        .map(|check| ReportRow {
            ok: matches!(check.status, Status::Pass | Status::Skip),
            status: check.status.label(),
            hint: check.hint.filter(|_| check.status != Status::Pass),
            check: check.name,
            detail: check.detail,
        })
        .collect()
}

/// The production nix probe: the one [`build_checks`] runs for the gate and [`run_doctor`] hands
/// to [`build_report_checks`], so the two cannot drift.
#[cfg(feature = "wallet")]
fn real_nix_probe() -> impl FnOnce() -> Check + 'static {
    // The single-user nix profile lives under the operator $HOME (`~/.nix-profile`).
    let user_home = user_home_dir();
    move || checks::check_nix(user_home)
}

/// The operator's `$HOME`, or `None` when unset or empty — never guessed as a relative path.
#[cfg(feature = "wallet")]
fn user_home_dir() -> Option<std::path::PathBuf> {
    std::env::var_os("HOME").and_then(|home| {
        if home.is_empty() {
            None
        } else {
            Some(std::path::PathBuf::from(home))
        }
    })
}

/// Resolve which home `maxplayer doctor` inspects and bootstrap it: the `--home <dir>` override when
/// given, else the default resolution (`MAXPLAYER_HOME`, then `~/.maxplayer`). Threading the override here
/// is the fix for issue #216 — before it, `doctor` always bootstrapped the default home and
/// reported on a seat nobody asked about. No network I/O: `bootstrap` only touches the filesystem.
#[cfg(feature = "wallet")]
fn resolve_doctor_home(
    home_override: Option<std::path::PathBuf>,
) -> Result<maxplayer_core::home::MaxplayerHome, maxplayer_core::home::HomeError> {
    use maxplayer_core::home;
    let root = match home_override {
        Some(root) => root,
        None => home::default_home_dir()?,
    };
    home::bootstrap(&root)
}

#[cfg(feature = "wallet")]
fn run_doctor(
    home_override: Option<std::path::PathBuf>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    run_doctor_with_nix_probe(home_override, real_nix_probe(), out, err)
}

/// [`run_doctor`] with the nix probe injected: the whole doctor path (home resolution, the registry
/// it picks, rendering, exit code) with only the nix verdict replaced, so a test can prove which
/// registry `maxplayer doctor` actually runs.
#[cfg(feature = "wallet")]
fn run_doctor_with_nix_probe(
    home_override: Option<std::path::PathBuf>,
    nix_probe: impl FnOnce() -> Check + 'static,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let home = match resolve_doctor_home(home_override) {
        Ok(home) => home,
        Err(error) => {
            let _ = writeln!(err, "{error}");
            return FAILURE;
        }
    };

    let _ = write!(out, "{}", report_preamble(&home.root));

    let results = run_checks(build_report_checks(&home, nix_probe));
    for result in &results {
        let _ = writeln!(out, "{}", result.render());
    }
    let code = exit_code(&results);
    let skips = results.iter().filter(|c| c.status == Status::Skip).count();
    // Name the skipped checks in the summary so a reader who scrolled past the SKIP lines still sees
    // that part of the report measured nothing, rather than counting the run as fully green (#1015).
    let _ = writeln!(
        out,
        "\n{} check(s), {skips} not applicable/not verified, exit {code}",
        results.len()
    );
    code
}

/// `maxplayer seller` startup readiness gate (issue #107 — auto-doctor, NOT a first-run wizard). Runs the
/// same registry as `maxplayer doctor` via [`build_checks`] (doctor differs only in reporting a
/// missing nix as SKIP on a home with no `[seller]`, see [`build_report_checks`]; the gate's nix
/// row is an advisory WARN that never blocks) and REFUSES to boot when any BLOCKING check
/// (`Status::Fail`) fails, echoing each failure's one-line fix hint. WARN checks are advisory: they
/// print but never block. Returns `Ok(())` when the box can sell, `Err(())` when it must not start.
///
/// The required (blocking) checks per the issue — agent adapter resolvable, at least one accepted
/// mint reachable, seller key present, relay reachable — each reports `Fail` on its own failure
/// path, so the gate needs no separate severity table. The mint check is deliberately aggregate:
/// it blocks only when EVERY accepted mint is unreachable (a single degraded mint is a `Warn`).
/// Non-critical checks (credential helper, telemetry) report `Pass`/`Warn` and never block.
///
/// Fail-closed is preserved, but a boot-time dependency BLIP is no longer fatal (issue #553): when
/// EVERY blocking failure is transient (relay unreachable, or every accepted mint unreachable) the
/// gate re-runs the checks with linear backoff up to [`READINESS_MAX_ATTEMPTS`] before refusing, so
/// an unsupervised seat rides out a relay/mint restart instead of dying to it. A single UNRECOVERABLE
/// failure (missing key, no mints configured, unresolvable agent/launcher, containment, home perms)
/// still refuses immediately — a re-run cannot fix a misconfiguration — and exhausting the transient
/// retries refuses with the identical exit-2 verdict a single-pass gate produced. The retry loop and
/// schedule live in [`run_readiness_with_retry`]; this wrapper only supplies the real check runner,
/// backoff and `std::thread::sleep` (the gate runs on a plain thread, not inside a runtime).
// Gated with the seller surface it gates (#360): `sell` is the sole caller and is `acp`-only, so on
// a buyer-only (wallet, no-acp) build this is correctly absent rather than dead. Every shipped build
// carrying `acp` also carries `wallet`, so the wallet-gated `checks` it calls are present.
///
/// `--skip-doctor` skips the gate entirely: no check runs, and the seller starts.
#[cfg(feature = "acp")]
pub fn sell_readiness_gate(
    home: &maxplayer_core::home::MaxplayerHome,
    unsafe_no_sandbox: bool,
    skip_doctor: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<(), ()> {
    if skip_doctor {
        let _ = writeln!(
            err,
            "maxplayer seller --skip-doctor: startup readiness checks bypassed (box may be unable to sell)"
        );
        return Ok(());
    }
    let _ = writeln!(
        out,
        "maxplayer seller — startup readiness checks (auto-doctor; pass --skip-doctor to bypass)"
    );
    run_readiness_with_retry(
        || run_checks(build_checks(home, unsafe_no_sandbox)),
        READINESS_MAX_ATTEMPTS,
        readiness_backoff,
        std::thread::sleep,
        out,
        err,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Report spec §12.1: a seller home's doctor shows `auto reports: on|off`, and `never` wins.
    #[cfg(feature = "wallet")]
    #[test]
    fn the_auto_reports_row_says_on_or_off() {
        let mut reports = maxplayer_core::home::ReportsConfig::default();
        let off = auto_reports_row(&reports);
        assert_eq!(
            (off.name.as_str(), off.status),
            ("auto reports", Status::Pass)
        );
        assert!(
            off.render().starts_with("PASS auto reports — off ("),
            "{}",
            off.render()
        );
        reports.send_on_error = true;
        assert!(
            auto_reports_row(&reports)
                .render()
                .starts_with("PASS auto reports — on (")
        );
        reports.auto = maxplayer_core::home::ReportsAuto::Never;
        assert!(
            auto_reports_row(&reports)
                .detail
                .starts_with("off (reports.auto = \"never\" wins")
        );
    }

    // The docs pointer on the doctor path. Before this, `maxplayer doctor` — the command an operator
    // runs when something is wrong — carried no route to the docs; only the
    // MCP handshake did, and a seller never sees that. Asserted against the ONE shared line, not a
    // copy of it, and on the pure preamble rather than a full report (which needs a relay, a mint
    // and a network), so the guard runs everywhere the unit tests do.
    #[test]
    fn doctor_usage_and_report_preamble_carry_the_docs_pointer() {
        let pointer = crate::skill::docs_pointer_line();
        let pointer = pointer.as_str();

        let mut usage = Vec::new();
        write_usage(&mut usage);
        let usage = String::from_utf8(usage).expect("utf8");
        assert!(
            usage.contains(pointer),
            "`doctor --help` must point at the docs:\n{usage}"
        );

        #[cfg(feature = "wallet")]
        {
            let preamble = report_preamble(std::path::Path::new("/tmp/example-home"));
            assert!(
                preamble.contains(pointer),
                "the doctor report must point at the docs:\n{preamble}"
            );
            assert!(
                preamble.contains("home=/tmp/example-home"),
                "the preamble still names the home it read:\n{preamble}"
            );
            assert!(
                preamble.ends_with('\n'),
                "each preamble line is terminated:\n{preamble:?}"
            );
        }
    }

    #[test]
    fn registry_runs_every_check_even_after_an_early_fail() {
        use std::cell::Cell;
        use std::rc::Rc;

        let ran = Rc::new(Cell::new(0usize));
        let checks: Vec<Box<dyn FnOnce() -> Check>> = vec![
            {
                let ran = Rc::clone(&ran);
                Box::new(move || {
                    ran.set(ran.get() + 1);
                    Check::fail("first", "boom", "fix")
                })
            },
            {
                let ran = Rc::clone(&ran);
                Box::new(move || {
                    ran.set(ran.get() + 1);
                    Check::warn("second", "meh", "fix")
                })
            },
            {
                let ran = Rc::clone(&ran);
                Box::new(move || {
                    ran.set(ran.get() + 1);
                    Check::pass("third", "ok")
                })
            },
        ];
        let results = run_checks(checks);
        assert_eq!(ran.get(), 3, "an early FAIL must not short-circuit later checks");
        assert_eq!(results.len(), 3);
        assert_eq!(exit_code(&results), FAILURE, "any FAIL ⇒ exit 1");
    }

    /// Review r3 L2: held sagas are a WARN row naming the count, kind, saga id and remediation; no
    /// held saga adds no row; an unreadable record is a WARN, never a FAIL.
    #[cfg(feature = "wallet")]
    #[test]
    fn held_sagas_row_names_each_held_saga_and_never_fails() {
        use maxplayer_core::payment_wallet::HeldSwap;
        assert!(checks::held_sagas_check(Ok(Vec::new())).is_none());
        let held = |kind: &str, id: &str| HeldSwap {
            saga_id: id.into(),
            kind: kind.into(),
            reason: "its outputs are not all back".into(),
            mint_url: "https://mint.example".into(),
            blocks_payments: kind == "send",
            transient: false,
        };
        let check = checks::held_sagas_check(Ok(vec![held("swap", "s-1"), held("send", "p-1")]))
            .expect("a row");
        assert_eq!(check.status, Status::Warn);
        let line = check.render();
        assert!(line.contains("swap_held=1 send_held=1"), "{line}");
        assert!(
            line.contains("payments refused at https://mint.example"),
            "{line}"
        );
        assert!(line.contains("swap s-1 at https://mint.example"), "{line}");
        assert!(line.contains("swap saga s-1 kept"), "{line}");
        assert!(line.contains("maxplayer wallet reconcile"), "{line}");
        let unread = checks::held_sagas_check(Err(
            maxplayer_core::wallet_ops::WalletOpsError::Wallet("db".into()),
        ))
        .expect("a row");
        assert_eq!(unread.status, Status::Warn);
    }

    #[test]
    fn exit_code_zero_when_only_pass_and_warn() {
        let results = vec![
            Check::pass("a", "ok"),
            Check::warn("b", "meh", "fix"),
            Check::pass("c", "ok"),
        ];
        assert_eq!(exit_code(&results), SUCCESS, "WARN alone must not fail the exit");
    }

    #[test]
    fn render_shows_fix_hint_only_when_not_pass() {
        assert!(!Check::pass("x", "ok").render().contains("fix:"));
        assert!(Check::fail("x", "bad", "do this").render().contains("(fix: do this)"));
        assert!(Check::warn("x", "hmm", "do this").render().contains("(fix: do this)"));
    }

    #[cfg(feature = "wallet")]
    #[test]
    fn relay_row_names_announced_maintenance_only_when_the_probe_failed() {
        use maxplayer_core::doctor::RelayProbe;
        use maxplayer_core::relay_maintenance::PlannedMaintenance;

        let planned = PlannedMaintenance {
            until: "2026-12-03T18:00:00Z".to_owned(),
            reason: "relay upgrade".to_owned(),
            retry_after_secs: Some(30),
            ends_in_secs: 600,
        };
        let url = "wss://relay.example";

        let down = checks::relay_check_verdict(url, Err("connect: HTTP error: 503".into()), Some(planned.clone()));
        assert_eq!(down.status, Status::Fail);
        assert!(down.transient, "a planned outage still clears on its own, so the boot gate may retry it");
        assert!(down.detail.contains("HTTP error: 503"), "{}", down.detail);
        assert!(down.detail.contains("PLANNED MAINTENANCE until 2026-12-03T18:00:00Z"), "{}", down.detail);
        assert!(down.detail.contains("not a crash"), "{}", down.detail);
        let hint = down.hint.clone().unwrap_or_default();
        assert!(hint.contains("wait until 2026-12-03T18:00:00Z"), "{hint}");
        assert!(!hint.contains("relay_url"), "a planned outage is not a config problem: {hint}");

        let crashed = checks::relay_check_verdict(url, Err("connect: connection refused".into()), None);
        assert_eq!(crashed.status, Status::Fail);
        assert!(crashed.transient);
        assert!(!crashed.detail.contains("MAINTENANCE"), "{}", crashed.detail);
        assert!(crashed.hint.unwrap_or_default().contains("relay_url"));

        // A reachable relay passes even if a flag is (still) published.
        let up = checks::relay_check_verdict(url, Ok(RelayProbe::Authenticated), Some(planned));
        assert_eq!(up.status, Status::Pass);
        assert!(!up.detail.contains("MAINTENANCE"), "{}", up.detail);
    }

    #[cfg(feature = "wallet")]
    #[test]
    fn only_an_unreachable_remote_relay_asks_about_maintenance() {
        use maxplayer_core::doctor::{RelayProbe, RELAY_PROBE_SHUTDOWN, RELAY_PROBE_UNREACHABLE};
        let remote = "wss://relay.example";
        let unreachable = Err(format!("{RELAY_PROBE_UNREACHABLE}HTTP error: 503 Service Unavailable"));
        assert!(checks::asks_about_maintenance(remote, &unreachable));
        assert!(checks::asks_about_maintenance(remote, &Err(RELAY_PROBE_SHUTDOWN.to_owned())));
        assert!(!checks::asks_about_maintenance("ws://127.0.0.1:7777", &unreachable));
        assert!(!checks::asks_about_maintenance(remote, &Ok(RelayProbe::Authenticated)));
        for local_or_refused in [
            "key parse: invalid secret key",
            "add relay: bad url",
            "parse relay url: invalid",
            "NIP-42 sign-in refused: restricted: not a relay member",
            "NIP-42 authentication failed (required for kind-1059 p-gated receive)",
        ] {
            assert!(
                !checks::asks_about_maintenance(remote, &Err(local_or_refused.to_owned())),
                "{local_or_refused}"
            );
        }
    }

    // Issue #107: a missing seller key must BLOCK `maxplayer seller` (Fail, not Warn) and carry a fix hint.
    #[cfg(feature = "wallet")]
    #[test]
    fn seller_key_check_blocks_when_absent() {
        use std::path::Path;
        let key = Path::new("/some/seat/home/key");
        assert_eq!(checks::check_seller_key(key, true).status, Status::Pass);
        let missing = checks::check_seller_key(key, false);
        assert_eq!(missing.status, Status::Fail, "a missing key must block boot");
        assert!(missing.render().contains("fix:"), "must give a fix hint");
    }

    // Issue #216 / #265: the key check names the RESOLVED home's key file, never a hardcoded
    // `~/.maxplayer/key`, so a `--home`/multi-home run cannot report about a home it did not read.
    #[cfg(feature = "wallet")]
    #[test]
    fn seller_key_check_names_the_resolved_home_not_hardcoded_default() {
        use std::path::Path;
        let key = Path::new("/srv/forge/workspaces/.buzzwire-demo-seat/key");
        let detail = checks::check_seller_key(key, true).render();
        assert!(
            detail.contains("/srv/forge/workspaces/.buzzwire-demo-seat/key"),
            "key check must name the home it inspected: {detail}"
        );
        assert!(
            !detail.contains("~/.maxplayer"),
            "key check must not hardcode ~/.maxplayer: {detail}"
        );
    }

    // ---- Issue #216: `maxplayer doctor` must honor `--home` and refuse unknown flags ----

    #[cfg(feature = "wallet")]
    #[test]
    fn doctor_parses_home_and_refuses_unknown_flags() {
        use std::path::PathBuf;
        assert_eq!(parse_doctor_args(&[]).unwrap(), None, "no args ⇒ default home");
        assert_eq!(
            parse_doctor_args(&["--home".into(), "/srv/seat-b".into()]).unwrap(),
            Some(PathBuf::from("/srv/seat-b")),
            "--home must be parsed, not dropped"
        );
        assert!(
            parse_doctor_args(&["--home".into()]).is_err(),
            "--home with no value must error"
        );
        // The heart of #216: a flag doctor does not understand must be REFUSED, never silently
        // dropped and answered about the default home.
        let unknown = parse_doctor_args(&["--bogus".into()]).unwrap_err();
        assert!(unknown.contains("unknown doctor option"), "{unknown}");
        assert!(
            parse_doctor_args(&["/srv/seat-b".into()]).is_err(),
            "a bare positional must be refused too"
        );
    }

    // Issue #216 red-prove: `doctor --home <tmp>` must inspect THAT home. Drop the `--home` threading
    // (make `resolve_doctor_home` ignore its override) and `home.root` becomes the default home, so
    // this assertion goes red. No network: `bootstrap` is filesystem-only.
    #[cfg(feature = "wallet")]
    #[test]
    fn doctor_honors_home_override_and_inspects_that_home() {
        use std::path::PathBuf;
        let tmp: PathBuf = std::env::temp_dir().join(format!(
            "maxplayer-doctor-home-216-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));

        let home = resolve_doctor_home(Some(tmp.clone())).expect("bootstrap the overridden home");
        assert_eq!(home.root, tmp, "doctor must bootstrap the --home dir, not the default");
        assert!(
            home.key_path.starts_with(&tmp),
            "the inspected key must live under the overridden home: {}",
            home.key_path.display()
        );

        // …and the key check reports about THAT home (ties #216 cosmetic / #265 residual).
        let present = maxplayer_core::home::key_file_present(&home);
        let detail = checks::check_seller_key(&home.key_path, present).render();
        assert!(
            detail.contains(&tmp.display().to_string()),
            "key check must name the overridden home: {detail}"
        );

        std::fs::remove_dir_all(&tmp).ok();
    }


    // ---- Relay token policy: information under `fresh-after-agent`, a gate under `long-lived` ----
    //
    // The mode an operator flips is `[sandbox] container_delivery_token`, and the failure it used to
    // buy was an HTTP 401 on the PUSH — after the agent ran and the buyer paid. These rows move that
    // answer to a doctor run. Every case injects the NIP-11 read, so none of them touches a network.

    #[cfg(feature = "wallet")]
    const TOKEN_POLICY_RELAY: &str = "wss://relay.example";
    /// The uid of an ordinary seller seat's container.
    #[cfg(feature = "wallet")]
    const NON_ROOT_UID: u32 = 1000;
    /// A seat whose daemon — and so whose container — runs as root.
    #[cfg(feature = "wallet")]
    const ROOT_UID: u32 = 0;
    #[cfg(feature = "wallet")]
    const TOKEN_POLICY_REMOTE: &str = "https://relay.example/git/abc/m0123.git";
    /// The shipped `container_delivery_token_cap_secs` default (6 h).
    #[cfg(feature = "wallet")]
    const TOKEN_POLICY_CAP: u64 = 21_600;

    /// A docker seat with container delivery on, in the named token mode.
    #[cfg(feature = "wallet")]
    fn token_mode_sandbox(
        token: Option<maxplayer_core::home::ContainerDeliveryToken>,
    ) -> Option<maxplayer_core::home::SandboxConfig> {
        use maxplayer_core::home::{SandboxConfig, SandboxMode};
        Some(SandboxConfig {
            mode: SandboxMode::Docker,
            image: Some("maxplayer/sandbox:test".into()),
            container_delivery: Some(true),
            container_delivery_token: token,
            ..Default::default()
        })
    }

    /// A docker seat that names NO container-delivery switch — the commonest seat there is, and the
    /// one the flipped default is for.
    #[cfg(feature = "wallet")]
    fn defaulted_docker_sandbox() -> Option<maxplayer_core::home::SandboxConfig> {
        use maxplayer_core::home::{SandboxConfig, SandboxMode};
        Some(SandboxConfig {
            mode: SandboxMode::Docker,
            image: Some("maxplayer/sandbox:test".into()),
            ..Default::default()
        })
    }

    /// A docker seat that has opted BACK to the host path.
    #[cfg(feature = "wallet")]
    fn opted_out_docker_sandbox() -> Option<maxplayer_core::home::SandboxConfig> {
        use maxplayer_core::home::{SandboxConfig, SandboxMode};
        Some(SandboxConfig {
            mode: SandboxMode::Docker,
            image: Some("maxplayer/sandbox:test".into()),
            container_delivery: Some(false),
            ..Default::default()
        })
    }

    /// A seat on the HOST delivery path must be answered from config alone. The probe panics, so a
    /// version that asked the relay anyway goes red here.
    ///
    /// Three seats reach the host path, and all three must ask nothing: a seat with no `[sandbox]`
    /// section, a launcher seat, and a docker seat that opted out with `container_delivery = false`.
    ///
    /// RED ON REVERT: fetch before the `container_delivery` branch and this test panics.
    #[cfg(feature = "wallet")]
    #[test]
    fn relay_token_policy_asks_nothing_on_the_host_delivery_path() {
        use maxplayer_core::home::{SandboxConfig, SandboxMode};

        let launcher = Some(SandboxConfig {
            mode: SandboxMode::Launcher,
            launcher: vec!["env".to_owned()],
            ..Default::default()
        });
        for sandbox in [None, launcher, opted_out_docker_sandbox()] {
            let check = checks::check_relay_token_policy_in(
                TOKEN_POLICY_RELAY.into(),
                Some(TOKEN_POLICY_REMOTE.into()),
                sandbox,
                NON_ROOT_UID,
                |_| panic!("a host-path seat must not read the relay's NIP-11 document"),
            );
            assert_eq!(check.status, Status::Pass, "{}", check.detail);
            assert!(
                check.detail.contains("delivery path: HOST"),
                "the row names the effective path: {}",
                check.detail
            );
            assert!(check.detail.contains("not asked"), "{}", check.detail);
        }
    }

    /// The row is where an operator reads the EFFECTIVE delivery path off, so it must name that path
    /// and the config state that decided it — for every row of the switch's table.
    ///
    /// ⛔ WHY THIS MATTERS. Container delivery is the default for a docker seat, so an upgrade moves
    /// the path with no config change. A row that said only "container delivery is on" would leave
    /// the operator unable to tell a default from a choice.
    #[cfg(feature = "wallet")]
    #[test]
    fn relay_token_policy_names_the_effective_delivery_path_and_the_reason() {
        use maxplayer_core::home::{SandboxConfig, SandboxMode};
        use maxplayer_core::relay_info::ScopedTokenSupport;

        // docker + absent ⇒ CONTAINER, credited to the default.
        let detail = checks::check_relay_token_policy_in(
            TOKEN_POLICY_RELAY.into(),
            Some(TOKEN_POLICY_REMOTE.into()),
            defaulted_docker_sandbox(),
            NON_ROOT_UID,
            |_| ScopedTokenSupport::Advertised(TOKEN_POLICY_CAP),
        )
        .detail;
        assert!(detail.contains("delivery path: CONTAINER"), "{detail}");
        assert!(detail.contains("the default for"), "the reason is the default: {detail}");

        // docker + true ⇒ CONTAINER, credited to the config.
        let detail = checks::check_relay_token_policy_in(
            TOKEN_POLICY_RELAY.into(),
            Some(TOKEN_POLICY_REMOTE.into()),
            token_mode_sandbox(None),
            NON_ROOT_UID,
            |_| ScopedTokenSupport::Advertised(TOKEN_POLICY_CAP),
        )
        .detail;
        assert!(detail.contains("delivery path: CONTAINER"), "{detail}");
        assert!(detail.contains("container_delivery = true"), "{detail}");

        // docker + false ⇒ HOST, named as the opt-out.
        let detail = checks::check_relay_token_policy_in(
            TOKEN_POLICY_RELAY.into(),
            Some(TOKEN_POLICY_REMOTE.into()),
            opted_out_docker_sandbox(),
            NON_ROOT_UID,
            |_| ScopedTokenSupport::Advertised(TOKEN_POLICY_CAP),
        )
        .detail;
        assert!(detail.contains("delivery path: HOST"), "{detail}");
        assert!(detail.contains("container_delivery = false"), "{detail}");

        // launcher ⇒ HOST, and the reason is the mode rather than the switch.
        let detail = checks::check_relay_token_policy_in(
            TOKEN_POLICY_RELAY.into(),
            Some(TOKEN_POLICY_REMOTE.into()),
            Some(SandboxConfig { mode: SandboxMode::Launcher, ..Default::default() }),
            NON_ROOT_UID,
            |_| ScopedTokenSupport::Advertised(TOKEN_POLICY_CAP),
        )
        .detail;
        assert!(detail.contains("delivery path: HOST"), "{detail}");
        assert!(detail.contains("launcher"), "the reason is the mode: {detail}");

        // The path is also named when the seat has no remote to push to.
        let detail = checks::check_relay_token_policy_in(
            TOKEN_POLICY_RELAY.into(),
            None,
            defaulted_docker_sandbox(),
            NON_ROOT_UID,
            |_| ScopedTokenSupport::Advertised(TOKEN_POLICY_CAP),
        )
        .detail;
        assert!(detail.contains("delivery path: CONTAINER"), "{detail}");
        assert!(detail.contains("git_remote"), "{detail}");
    }

    /// The default token mode is `fresh-after-agent`, which depends on no relay feature — so a
    /// docker seat that never named the switch can never be BLOCKED by this row, whatever the relay
    /// answers. This is what keeps the flipped default from turning a relay hiccup into a seat that
    /// will not boot.
    #[cfg(feature = "wallet")]
    #[test]
    fn the_defaulted_docker_seat_is_never_blocked_by_the_relay_token_row() {
        use maxplayer_core::relay_info::ScopedTokenSupport;

        for support in [
            ScopedTokenSupport::Advertised(TOKEN_POLICY_CAP),
            ScopedTokenSupport::Advertised(1),
            ScopedTokenSupport::Absent,
            ScopedTokenSupport::Unknown("dns error".into()),
        ] {
            let check = checks::check_relay_token_policy_in(
                TOKEN_POLICY_RELAY.into(),
                Some(TOKEN_POLICY_REMOTE.into()),
                defaulted_docker_sandbox(),
                NON_ROOT_UID,
                |_| support.clone(),
            );
            assert_eq!(
                check.status,
                Status::Pass,
                "the new default must never block a boot: {}",
                check.detail
            );
        }
    }

    /// A ROOT seat (container uid 0) that never named the key is on the HOST path, the row says root
    /// decided it, and no relay is read. With `container_delivery = true` it is on the container
    /// path, credited to the config, with the warning. RED ON REVERT: the row called root + absent
    /// the docker default while the policy resolved it to the host path.
    #[cfg(feature = "wallet")]
    #[test]
    fn relay_token_policy_names_the_root_posture() {
        use maxplayer_core::relay_info::ScopedTokenSupport;

        let detail = checks::check_relay_token_policy_in(
            TOKEN_POLICY_RELAY.into(),
            Some(TOKEN_POLICY_REMOTE.into()),
            defaulted_docker_sandbox(),
            ROOT_UID,
            |_| panic!("a root seat on the host path must not read the relay's NIP-11 document"),
        )
        .detail;
        assert!(detail.contains("delivery path: HOST"), "{detail}");
        assert!(detail.contains("root"), "the reason is the uid: {detail}");
        assert!(detail.contains("container_delivery = true"), "names the opt-in: {detail}");

        let detail = checks::check_relay_token_policy_in(
            TOKEN_POLICY_RELAY.into(),
            Some(TOKEN_POLICY_REMOTE.into()),
            token_mode_sandbox(None),
            ROOT_UID,
            |_| ScopedTokenSupport::Advertised(TOKEN_POLICY_CAP),
        )
        .detail;
        assert!(detail.contains("delivery path: CONTAINER"), "{detail}");
        assert!(detail.contains("container_delivery = true"), "{detail}");
        assert!(detail.contains("root"), "the warning stays: {detail}");
    }

    /// `fresh-after-agent` PASSes whatever the relay says — it needs no relay feature — and the row
    /// still reports the answer plus what it means for the other mode.
    #[cfg(feature = "wallet")]
    #[test]
    fn relay_token_policy_is_information_in_fresh_after_agent_mode() {
        use maxplayer_core::relay_info::ScopedTokenSupport;

        for support in [
            ScopedTokenSupport::Advertised(TOKEN_POLICY_CAP),
            ScopedTokenSupport::Absent,
            ScopedTokenSupport::Unknown("connection refused".into()),
        ] {
            let check = checks::check_relay_token_policy_in(
                TOKEN_POLICY_RELAY.into(),
                Some(TOKEN_POLICY_REMOTE.into()),
                token_mode_sandbox(None), // None ⇒ the default, `fresh-after-agent`
                NON_ROOT_UID,
                |_| support.clone(),
            );
            assert_eq!(
                check.status,
                Status::Pass,
                "fresh-after-agent must never block on the relay's answer: {}",
                check.detail
            );
            assert!(
                check.detail.contains("fresh-after-agent"),
                "names the mode in use: {}",
                check.detail
            );
            assert!(
                check.detail.contains("long-lived"),
                "and what the answer means for the other mode: {}",
                check.detail
            );
        }
    }

    /// `long-lived` against a relay that advertises nothing is exactly the surprise this row exists
    /// to remove: FAIL, with the working mode named in the fix.
    #[cfg(feature = "wallet")]
    #[test]
    fn relay_token_policy_fails_in_long_lived_mode_when_the_field_is_missing() {
        use maxplayer_core::home::ContainerDeliveryToken;
        use maxplayer_core::relay_info::ScopedTokenSupport;

        let check = checks::check_relay_token_policy_in(
            TOKEN_POLICY_RELAY.into(),
            Some(TOKEN_POLICY_REMOTE.into()),
            token_mode_sandbox(Some(ContainerDeliveryToken::LongLived)),
            NON_ROOT_UID,
            |_| ScopedTokenSupport::Absent,
        );
        assert_eq!(check.status, Status::Fail, "{}", check.detail);
        assert!(check.detail.contains("long-lived"), "{}", check.detail);
        assert!(
            check.detail.contains("scoped_token_max_lifetime_secs"),
            "names the missing field: {}",
            check.detail
        );
        let rendered = check.render();
        assert!(
            rendered.contains("fresh-after-agent"),
            "the fix names the mode that works: {rendered}"
        );
    }

    /// A relay that advertises LESS than this seat is configured for prints both numbers, so the
    /// operator can fix either side.
    #[cfg(feature = "wallet")]
    #[test]
    fn relay_token_policy_fails_when_the_advertised_cap_is_smaller_than_the_configured_one() {
        use maxplayer_core::home::ContainerDeliveryToken;
        use maxplayer_core::relay_info::ScopedTokenSupport;

        let check = checks::check_relay_token_policy_in(
            TOKEN_POLICY_RELAY.into(),
            Some(TOKEN_POLICY_REMOTE.into()),
            token_mode_sandbox(Some(ContainerDeliveryToken::LongLived)),
            NON_ROOT_UID,
            |_| ScopedTokenSupport::Advertised(600),
        );
        assert_eq!(check.status, Status::Fail, "{}", check.detail);
        assert!(check.detail.contains("600"), "advertised: {}", check.detail);
        assert!(
            check.detail.contains(&TOKEN_POLICY_CAP.to_string()),
            "configured: {}",
            check.detail
        );
    }

    /// An unreachable relay is UNKNOWN, and unknown FAILs in `long-lived`: nothing proves the relay
    /// honours the expiration tag, so the row must not read silence as support.
    #[cfg(feature = "wallet")]
    #[test]
    fn relay_token_policy_fails_in_long_lived_mode_when_the_relay_cannot_be_read() {
        use maxplayer_core::home::ContainerDeliveryToken;
        use maxplayer_core::relay_info::ScopedTokenSupport;

        let check = checks::check_relay_token_policy_in(
            TOKEN_POLICY_RELAY.into(),
            Some(TOKEN_POLICY_REMOTE.into()),
            token_mode_sandbox(Some(ContainerDeliveryToken::LongLived)),
            NON_ROOT_UID,
            |_| ScopedTokenSupport::Unknown("dns error".into()),
        );
        assert_eq!(check.status, Status::Fail, "{}", check.detail);
        assert!(check.detail.contains("dns error"), "{}", check.detail);
    }

    /// The healthy `long-lived` case: a relay that advertises a cap at or above the seat's own.
    #[cfg(feature = "wallet")]
    #[test]
    fn relay_token_policy_passes_in_long_lived_mode_when_the_relay_advertises_enough() {
        use maxplayer_core::home::ContainerDeliveryToken;
        use maxplayer_core::relay_info::ScopedTokenSupport;

        let check = checks::check_relay_token_policy_in(
            TOKEN_POLICY_RELAY.into(),
            Some(TOKEN_POLICY_REMOTE.into()),
            token_mode_sandbox(Some(ContainerDeliveryToken::LongLived)),
            NON_ROOT_UID,
            |_| ScopedTokenSupport::Advertised(TOKEN_POLICY_CAP),
        );
        assert_eq!(check.status, Status::Pass, "{}", check.detail);
        assert!(
            check.detail.contains(&TOKEN_POLICY_CAP.to_string()),
            "{}",
            check.detail
        );
    }

    /// A BYO https remote takes no NIP-98 header, so no scoped token exists to cap. Reported, never
    /// failed, and asked of no relay.
    #[cfg(feature = "wallet")]
    #[test]
    fn relay_token_policy_is_inert_on_a_remote_that_takes_no_scoped_token() {
        use maxplayer_core::home::ContainerDeliveryToken;

        let check = checks::check_relay_token_policy_in(
            TOKEN_POLICY_RELAY.into(),
            Some("https://github.com/owner/repo.git".into()),
            token_mode_sandbox(Some(ContainerDeliveryToken::LongLived)),
            NON_ROOT_UID,
            |_| panic!("a remote that takes no scoped token must not read the relay's document"),
        );
        assert_eq!(check.status, Status::Pass, "{}", check.detail);
        assert!(check.detail.contains("not relay-git"), "{}", check.detail);
    }

    // ---- Issue #357: the sandbox launcher must resolve before the seat advertises ----

    // The check is non-inert: a launcher that cannot spawn FAILs, a resolvable one PASSes, and an
    // unsandboxed seat (no launcher) is a no-op PASS rather than a spurious FAIL. No network / no
    // spawn — `argv0_resolvable` is a PATH/file lookup only.
    #[cfg(feature = "wallet")]
    #[test]
    fn sandbox_launcher_check_fails_only_on_an_unresolvable_launcher() {
        use maxplayer_core::home::{SandboxConfig, SandboxMode};

        let bogus = checks::check_sandbox_launcher(Some(SandboxConfig {
            mode: SandboxMode::Launcher,
            launcher: vec!["definitely-not-a-real-binary-xyz".into()],
            image: None,
            forward_env: Vec::new(),
            runtime: None,
            ..Default::default()
        }));
        assert_eq!(
            bogus.status,
            Status::Fail,
            "an unresolvable launcher must block boot: {}",
            bogus.render()
        );
        assert!(bogus.render().contains("fix:"), "a FAIL must carry a fix hint");

        // An existing file always resolves; the test binary itself is one, so this holds on any box.
        let real = std::env::current_exe()
            .expect("current exe")
            .to_string_lossy()
            .into_owned();
        assert_eq!(
            checks::check_sandbox_launcher(Some(SandboxConfig {
                mode: SandboxMode::Launcher,
                launcher: vec![real],
                image: None,
                forward_env: Vec::new(),
                runtime: None,
                ..Default::default()
            }))
            .status,
            Status::Pass,
            "a resolvable launcher must PASS"
        );

        assert_eq!(
            checks::check_sandbox_launcher(None).status,
            Status::Pass,
            "an unsandboxed seat (no [sandbox]) must not FAIL"
        );
    }

    #[cfg(feature = "wallet")]
    fn contained_probe_launcher() -> maxplayer_core::home::SandboxConfig {
        maxplayer_core::home::SandboxConfig {
            mode: maxplayer_core::home::SandboxMode::Launcher,
            launcher: vec![
                "/bin/sh".into(),
                "-c".into(),
                "printf 'canary_read=denied\\nworkdir_write=ok\\n'".into(),
            ],
            image: None,
            forward_env: Vec::new(),
            runtime: None,
            ..Default::default()
        }
    }

    /// The same shape as [`contained_probe_launcher`] with the canary leg inverted: the payload READ
    /// the file it must not reach. Needed wherever a test has to tell the two severities apart — a
    /// contained launcher passes on both branches, so it cannot discriminate.
    fn uncontained_probe_launcher() -> maxplayer_core::home::SandboxConfig {
        maxplayer_core::home::SandboxConfig {
            launcher: vec![
                "/bin/sh".into(),
                "-c".into(),
                "printf 'canary_read=ok\\nworkdir_write=ok\\n'".into(),
            ],
            ..contained_probe_launcher()
        }
    }

    #[cfg(feature = "wallet")]
    fn containment_test_home(label: &str) -> std::path::PathBuf {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock after Unix epoch")
            .as_nanos();
        std::env::temp_dir().join(format!(
            "maxplayer-doctor-containment-{label}-{}-{stamp}",
            std::process::id()
        ))
    }

    #[cfg(feature = "wallet")]
    #[test]
    fn containment_pass_names_the_assumed_platform_model() {
        let home = containment_test_home("assumed-model");
        let check = checks::check_sandbox_containment(
            Some(contained_probe_launcher()),
            home.clone(),
            checks::SeatExposure::CLOSED,
            false,
        );

        assert_eq!(check.status, Status::Pass, "{}", check.render());
        #[cfg(target_os = "macos")]
        assert!(
            check
                .detail
                .contains("assumed deny-list for this platform"),
            "macOS PASS must name the assumed deny-list model:\n{}",
            check.detail
        );
        #[cfg(not(target_os = "macos"))]
        assert!(
            check
                .detail
                .contains("assumed allow-list for this platform"),
            "non-macOS PASS must name the assumed allow-list model:\n{}",
            check.detail
        );

        std::fs::remove_dir_all(home).ok();
    }

    #[cfg(feature = "wallet")]
    #[test]
    fn containment_messages_name_each_model_on_every_contained_branch() {
        use crate::sandbox_probe::ContainmentModel;

        for (model, clause) in [
            (
                ContainmentModel::AllowList,
                "assumed allow-list for this platform: unprobed paths fail closed",
            ),
            (
                ContainmentModel::DenyList,
                "assumed deny-list for this platform: probed paths only — unlisted paths remain reachable",
            ),
        ] {
            let home = containment_test_home(match model {
                ContainmentModel::AllowList => "allow-list",
                ContainmentModel::DenyList => "deny-list",
            });
            let expected_pass = format!(
                "launcher confines: a file outside the workdir was refused, the workdir was writable ({clause})"
            );
            let named_only = checks::check_sandbox_containment_with_model(
                Some(contained_probe_launcher()),
                home.clone(),
                checks::SeatExposure::CLOSED,
                false,
                model,
            );
            assert_eq!(named_only.status, Status::Pass, "{}", named_only.render());
            assert_eq!(named_only.detail, expected_pass);

            let open_pool = checks::check_sandbox_containment_with_model(
                Some(contained_probe_launcher()),
                home.clone(),
                checks::SeatExposure { open_pool: true, ..checks::SeatExposure::CLOSED },
                false,
                model,
            );
            assert_eq!(open_pool.status, Status::Pass, "{}", open_pool.render());
            assert_eq!(open_pool.detail, expected_pass);

            // The targeted surface alone must reach the same verdict as the pool: a contained
            // launcher passes either way, and the point of asserting it here is that the exposure
            // type — not just the pool flag — is what the check now reads.
            let open_targeted = checks::check_sandbox_containment_with_model(
                Some(contained_probe_launcher()),
                home.clone(),
                checks::SeatExposure { open_targeted: true, ..checks::SeatExposure::CLOSED },
                false,
                model,
            );
            assert_eq!(open_targeted.status, Status::Pass, "{}", open_targeted.render());
            assert_eq!(open_targeted.detail, expected_pass);

            let overridden = checks::check_sandbox_containment_with_model(
                Some(contained_probe_launcher()),
                home.clone(),
                checks::SeatExposure { open_pool: true, ..checks::SeatExposure::CLOSED },
                true,
                model,
            );
            assert_eq!(overridden.status, Status::Warn, "{}", overridden.render());
            assert_eq!(
                overridden.detail,
                format!(
                    "--unsafe-no-sandbox passed, though the launcher does confine ({clause})"
                )
            );

            std::fs::remove_dir_all(home).ok();
        }
    }

    // THE REASONING FIX, ASSERTED AS BEHAVIOUR. Before the three-knob split these checks keyed on
    // `claim_open_pool` alone, which meant a seat exposed to strangers through the TARGETED surface
    // got the soft advisory written for a seat that chose its counterparties. The severity must now
    // turn on whether a stranger can arrive at all, by EITHER surface.
    //
    // The foils are what make this more than a restatement: the closed seat is checked too, so a
    // predicate that simply always escalated would fail here rather than look correct.
    #[test]
    fn stranger_exposure_escalates_severity_on_either_surface() {
        use checks::{EngineProbe, EngineVersion};
        let below =
            EngineProbe::Reported(EngineVersion::parse("24.0.9").expect("'24.0.9' must parse"));

        assert_eq!(
            checks::fold_sandbox_engine_floor(&below, None, false).status,
            Status::Warn,
            "a seat only its named buyers can reach stays advisory"
        );
        assert_eq!(
            checks::fold_sandbox_engine_floor(&below, None, true).status,
            Status::Fail,
            "a seat strangers can reach blocks — on EITHER surface, which is what the caller now computes"
        );
    }

    // The caller is where the two surfaces are OR-ed into the severity bool, so it is the caller that
    // this pins. A regression that reverted the wiring to `claim_open_pool` alone would leave every
    // check function above correct and still under-report a targeted-open seat.
    #[test]
    fn either_open_surface_alone_counts_as_serving_strangers() {
        // Asserted through `serves_strangers()` rather than by re-deriving `open_pool ||
        // open_targeted` at the call site: repeating the expression under test would restate the
        // implementation and pass under any rewrite of it, including one that dropped a surface.
        assert!(
            checks::SeatExposure { open_pool: true, ..checks::SeatExposure::CLOSED }
                .serves_strangers(),
            "the open pool alone must count as stranger-serving"
        );
        assert!(
            checks::SeatExposure { open_targeted: true, ..checks::SeatExposure::CLOSED }
                .serves_strangers(),
            "the targeted surface alone must count — this is the one the old claim_open_pool proxy missed"
        );
        assert!(
            checks::SeatExposure {
                open_pool: true,
                open_targeted: true,
                ..checks::SeatExposure::CLOSED
            }
            .serves_strangers(),
            "both together, obviously"
        );
        assert!(
            !checks::SeatExposure::CLOSED.serves_strangers(),
            "and a seat only its named buyers can reach must NOT — without this the rest is vacuous"
        );
    }

    // ⛔ THE ALLOWLIST IS NOT PART OF THIS ANSWER ANY MORE (#923), AND THIS TEST IS THE INVERSION OF
    // THE ONE IT REPLACES. That test asserted `!fenced.serves_strangers()` — that naming a buyer made
    // a seat stranger-free whatever its flags said — on the premise that `classify_offer` refuses an
    // unnamed buyer ahead of both open surfaces. #923 deleted that precedence, so the premise is
    // false and the assertion inverts: a listed buyer sits ALONGSIDE an open route, and the route
    // still admits strangers.
    //
    // This is the direction that matters. The old form under-reported a genuinely stranger-facing
    // seat as advisory across engine-floor, containment and home-permission severity, and `doctor`
    // is also the boot readiness gate — so the seat booted uncontained with nothing blocking.
    //
    // RED ON REVERT: restore `!self.allowlist_populated() && self.open_surface_configured()` in
    // `SeatExposure::serves_strangers` — every `listed` assertion below flips to false.
    //
    // One variable: the allowlist. Each flag combination is asserted with it empty and populated,
    // so a predicate that ignored the flags entirely fails the foil rather than reading correct.
    #[test]
    fn either_open_flag_serves_strangers_even_with_a_populated_allowlist() {
        for (open_pool, open_targeted, label) in [
            (true, false, "the open pool"),
            (false, true, "the targeted surface"),
            (true, true, "both surfaces"),
        ] {
            let no_list =
                checks::SeatExposure { open_pool, open_targeted, ..checks::SeatExposure::CLOSED };
            assert!(
                no_list.serves_strangers(),
                "CONTROL: with no allowlist, {label} must serve strangers"
            );
            let listed = checks::SeatExposure { named_buyers: 1, ..no_list };
            assert!(
                listed.serves_strangers(),
                "#923: naming a buyer must NOT un-open {label} — the list admits who it names and \
                 vetoes nothing, so strangers still arrive through the open route"
            );
        }
    }

    // ⛔ AN ENTRY THAT MATCHES NOBODY FENCES NOBODY (#923). It admits no one, and since the list no
    // longer vetoes the flags it also shuts nothing — so a list of junk beside an open route leaves
    // the route wide open. The test it replaces asserted the opposite on both counts, which was the
    // most dangerous cell in the old table: an operator with a typo'd allowlist and an open flag was
    // reported as reachable-by-nobody while strangers were being admitted.
    //
    // RED ON REVERT: restore the `!self.allowlist_populated() &&` conjunct in `serves_strangers` —
    // both assertions below flip.
    #[test]
    fn an_unusable_allowlist_entry_fences_nothing() {
        let junk_and_open = checks::SeatExposure {
            open_pool: true,
            open_targeted: true,
            named_buyers: 0,
            unusable_buyers: 1,
        };
        assert!(
            junk_and_open.serves_strangers(),
            "an entry that can never match cannot close a surface — both routes are still open"
        );
        assert!(
            !junk_and_open.is_unreachable(),
            "and the seat IS reachable: the open routes carry it, whatever the junk entry does"
        );
        // FOIL: the same junk list with both routes OFF really does reach nobody.
        let junk_and_closed =
            checks::SeatExposure { named_buyers: 0, unusable_buyers: 1, ..checks::SeatExposure::CLOSED };
        assert!(
            !junk_and_closed.serves_strangers() && junk_and_closed.is_unreachable(),
            "with no usable entry and no open route, nothing can arrive"
        );
    }

    // THE SEVERITY CONSUMERS, WHICH IS WHERE THE BUG WAS ACTUALLY FELT — asserting the derivation
    // alone would leave a caller free to re-derive the old expression and stay green.
    // ⛔ THE SEVERITY CELL #923 FLIPS, AND THE ONE WORTH THE MOST CARE. This replaces
    // `an_allowlist_keeps_an_open_flag_advisory_at_the_engine_floor`, which asserted `Status::Warn`
    // for `{open_pool: true, named_buyers: 1}` — advisory — on the premise that the allowlist fenced
    // the pool. It does not fence it any more, so that seat genuinely runs strangers' code and the
    // floor must BLOCK. The old FOIL (same flag, no allowlist) blocked already, so post-#923 the two
    // agree; the discriminator is now the allowlist-OFF case below, which must stay advisory.
    //
    // RED ON REVERT: restore the `!self.allowlist_populated() &&` conjunct in `serves_strangers` —
    // the first assertion drops back to Warn.
    #[test]
    fn an_open_flag_blocks_at_the_engine_floor_even_with_an_allowlist() {
        use checks::{EngineProbe, EngineVersion};
        let below =
            EngineProbe::Reported(EngineVersion::parse("24.0.9").expect("'24.0.9' must parse"));
        let open_and_listed =
            checks::SeatExposure { open_pool: true, named_buyers: 1, ..checks::SeatExposure::CLOSED };
        assert_eq!(
            checks::fold_sandbox_engine_floor(&below, None, open_and_listed.serves_strangers())
                .status,
            Status::Fail,
            "#923: an open pool admits strangers whatever the list holds, so the floor must BLOCK"
        );
        // FOIL: a seat with a list and NO open route is genuinely stranger-free and stays advisory.
        // Without this, the assertion above is satisfied by a predicate that simply always blocks.
        let listed_and_closed =
            checks::SeatExposure { named_buyers: 1, ..checks::SeatExposure::CLOSED };
        assert_eq!(
            checks::fold_sandbox_engine_floor(&below, None, listed_and_closed.serves_strangers())
                .status,
            Status::Warn,
            "FOIL: with both routes off the list really is the only way in — advisory, not blocking"
        );
    }

    // Containment takes the exposure TYPE rather than a precomputed bool, so it is the consumer that
    // could most easily keep its own derivation. Needs an UNCONTAINED launcher: with a contained one
    // both severities pass and the assertion cannot discriminate.
    // The containment twin of the engine-floor cell above, and it takes the exposure TYPE rather
    // than a precomputed bool — so it is the consumer that could most easily keep its own stale
    // derivation. Needs an UNCONTAINED launcher: with a contained one both severities pass and the
    // assertion cannot discriminate.
    //
    // RED ON REVERT: restore the `!self.allowlist_populated() &&` conjunct in `serves_strangers` —
    // the open-and-listed seat drops back to Warn while running an unconfined launcher.
    #[cfg(feature = "wallet")]
    #[test]
    fn an_open_flag_blocks_containment_even_with_an_allowlist() {
        let home = containment_test_home("listed-open-flag");
        let open_and_listed = checks::check_sandbox_containment_with_model(
            Some(uncontained_probe_launcher()),
            home.clone(),
            checks::SeatExposure { open_pool: true, named_buyers: 1, ..checks::SeatExposure::CLOSED },
            false,
            crate::sandbox_probe::ContainmentModel::AllowList,
        );
        assert_eq!(
            open_and_listed.status,
            Status::Fail,
            "#923: an open pool beside a list still runs strangers' code, so an unconfined launcher \
             must BLOCK:\n{}",
            open_and_listed.render()
        );
        // FOIL: identical launcher, same list, BOTH routes off — genuinely stranger-free, advisory.
        let listed_and_closed = checks::check_sandbox_containment_with_model(
            Some(uncontained_probe_launcher()),
            home.clone(),
            checks::SeatExposure { named_buyers: 1, ..checks::SeatExposure::CLOSED },
            false,
            crate::sandbox_probe::ContainmentModel::AllowList,
        );
        assert_eq!(
            listed_and_closed.status,
            Status::Warn,
            "FOIL: with both routes off the seat runs only work from buyers it named:\n{}",
            listed_and_closed.render()
        );
        std::fs::remove_dir_all(home).ok();
    }

    /// ⛔ THE DETAIL MUST NOT CLAIM THIS SEAT NAMED ANYONE. A fresh closed seat is reachable by
    /// NOBODY; saying it is "reachable only by buyers it named" states a config the operator does
    /// not have, in the finding they read first. Asserted on the RENDERED output because that is
    /// what an operator sees.
    #[cfg(feature = "wallet")]
    #[test]
    fn containment_warn_on_a_closed_seat_does_not_claim_it_named_buyers() {
        let home = containment_test_home("closed-prose");
        let check = checks::check_sandbox_containment_with_model(
            Some(uncontained_probe_launcher()),
            home.clone(),
            checks::SeatExposure::CLOSED,
            false,
            crate::sandbox_probe::ContainmentModel::AllowList,
        );
        let rendered = check.render();
        assert_eq!(check.status, Status::Warn, "{rendered}");
        assert!(
            !rendered.contains("reachable only by buyers it named"),
            "a seat that named nobody must not be described as reachable by its named buyers:\n{rendered}"
        );
        assert!(
            rendered.contains("claim NOTHING as configured"),
            "the remedy must say the seat is reachable by nothing at all:\n{rendered}"
        );
        std::fs::remove_dir_all(home).ok();
    }

    /// ⛔ THE JUNK-ONLY STATE, AND #923 MOVES IT FROM ADVISORY TO BLOCKING. The old test asserted
    /// `Status::Warn` here on the premise that a populated list — even a list of typos — shut both
    /// surfaces. It shuts nothing now, so a seat whose every entry is junk and whose routes are both
    /// open is fully stranger-facing, and an unconfined launcher on it must FAIL. This was the
    /// worst cell in the old table: the operator's typo bought them a softened containment verdict.
    ///
    /// The advisory-with-junk state still exists and is covered by the FOIL: same junk list, both
    /// routes off.
    ///
    /// RED ON REVERT: restore the `!self.allowlist_populated() &&` conjunct in `serves_strangers` —
    /// the first status drops back to Warn.
    #[cfg(feature = "wallet")]
    #[test]
    fn containment_blocks_on_a_junk_allowlist_with_both_routes_open() {
        let home = containment_test_home("junk-prose");
        let check = checks::check_sandbox_containment_with_model(
            Some(uncontained_probe_launcher()),
            home.clone(),
            // Both routes ON and a list that matches nobody: nothing is fenced, everything arrives.
            checks::SeatExposure {
                open_pool: true,
                open_targeted: true,
                named_buyers: 0,
                unusable_buyers: 2,
            },
            false,
            crate::sandbox_probe::ContainmentModel::AllowList,
        );
        let rendered = check.render();
        assert_eq!(
            check.status, Status::Fail,
            "#923: a junk list fences nothing, so both open routes make this stranger-facing:\n{rendered}"
        );
        assert!(
            !rendered.contains("reachable only by buyers it named"),
            "an all-unusable allowlist names nobody reachable:\n{rendered}"
        );

        // FOIL: identical junk list, both routes OFF — nothing arrives, so this stays advisory and
        // must still tell the operator the entries are why.
        let closed = checks::check_sandbox_containment_with_model(
            Some(uncontained_probe_launcher()),
            home.clone(),
            checks::SeatExposure { named_buyers: 0, unusable_buyers: 2, ..checks::SeatExposure::CLOSED },
            false,
            crate::sandbox_probe::ContainmentModel::AllowList,
        );
        let closed_rendered = closed.render();
        assert_eq!(
            closed.status, Status::Warn,
            "FOIL: a junk list with both routes off reaches nobody — advisory:\n{closed_rendered}"
        );
        assert!(
            closed_rendered.contains("entry is unusable"),
            "the operator must be told the entries are why nothing arrives:\n{closed_rendered}"
        );
        std::fs::remove_dir_all(home).ok();
    }

    /// The FOIL for both above, and #923 REVERSES WHAT IT CREDITS. The old test required the remedy
    /// to say the softening was "bought by the ALLOWLIST, not by the flags being off" — true while a
    /// populated list fenced both surfaces. It is now exactly backwards: the list admits the buyers
    /// it names and vetoes nothing, so what makes this seat stranger-free is that BOTH routes are
    /// off. Crediting the list would tell an operator they may open a route and stay advisory, which
    /// is the false permission this whole widening exists to remove.
    ///
    /// Still a FOIL for the same reason: without it, a remedy that never mentions why the seat is
    /// closed would satisfy the two tests above.
    ///
    /// RED ON REVERT: restore the `named_buyers > 0` branch of `not_stranger_facing_remedy` to
    /// crediting the allowlist — the attribution assertion below fails.
    #[cfg(feature = "wallet")]
    #[test]
    fn containment_warn_on_a_named_seat_credits_the_closed_routes_not_the_list() {
        let home = containment_test_home("named-prose");
        let check = checks::check_sandbox_containment_with_model(
            Some(uncontained_probe_launcher()),
            home.clone(),
            checks::SeatExposure { named_buyers: 2, ..checks::SeatExposure::CLOSED },
            false,
            crate::sandbox_probe::ContainmentModel::AllowList,
        );
        let rendered = check.render();
        assert_eq!(check.status, Status::Warn, "{rendered}");
        assert!(
            rendered.contains("bought by the routes being CLOSED"),
            "the softening must be attributed to both open routes being off, never to the list:\n{rendered}"
        );
        assert!(
            !rendered.contains("bought by the ALLOWLIST"),
            "#923: crediting the allowlist tells the operator they can open a route and stay \
             advisory, which is false:\n{rendered}"
        );
        std::fs::remove_dir_all(home).ok();
    }

    // A SEAT WITH NO WAY IN IS ADVISORY, NOT A REFUSAL. bob's ruling: it warns that it needs a route
    // rather than refusing to boot — the documented first run writes exactly this config, so failing
    // here would refuse the boot we document and restart-loop our own compose.
    #[test]
    fn seat_reachability_warns_a_seat_nothing_can_reach() {
        let check = checks::check_seat_reachability(checks::SeatExposure::CLOSED);
        assert_eq!(check.status, Status::Warn, "{}", check.render());
    }

    // ⛔ SEPARATE TEST, BECAUSE THE STATUS AND THE TEXT FAIL FOR DIFFERENT REASONS — and with the
    // check downgraded to advisory this text is the ONLY thing telling an operator how to become
    // reachable. bob named three routes; a list that names two is the whole failure mode of the
    // downgrade, and it is invisible from the status alone.
    #[test]
    fn the_unreachable_finding_names_all_three_routes_in() {
        // Asserted against the RENDERED finding — the string an operator actually reads — rather
        // than a field, so a hint that stops being rendered cannot keep this test green.
        let rendered = checks::check_seat_reachability(checks::SeatExposure::CLOSED).render();
        for route in ["accept_offers_only_from", "accept_open_targeted", "claim_open_pool"] {
            assert!(
                rendered.contains(route),
                "the finding must name `{route}` as a route back to reachable:\n{rendered}"
            );
        }
    }

    // Each of the three routes in must clear it — a check that warned regardless of config would
    // satisfy the assertions above and be worthless.
    #[test]
    fn seat_reachability_passes_on_each_route_in() {
        for (exposure, label) in [
            (
                checks::SeatExposure { named_buyers: 1, ..checks::SeatExposure::CLOSED },
                "a named buyer",
            ),
            (
                checks::SeatExposure { open_targeted: true, ..checks::SeatExposure::CLOSED },
                "the targeted surface",
            ),
            (
                checks::SeatExposure { open_pool: true, ..checks::SeatExposure::CLOSED },
                "the open pool",
            ),
        ] {
            let check = checks::check_seat_reachability(exposure);
            assert_eq!(check.status, Status::Pass, "{label} must be a way in:\n{}", check.render());
        }
    }

    // ⛔ THE INERT FINDING IS GONE, AND ITS ABSENCE IS THE ASSERTION (#923). This replaces
    // `seat_reachability_warns_when_an_open_flag_cannot_fire`, which required the detail to contain
    // "INERT" and name the flag that could not fire. Both open flags fire now, so warning that one
    // cannot would tell an operator their public route is shut while strangers arrive through it —
    // and this check's own text is the only thing telling them what their routes are.
    //
    // Asserted as a PASS that names BOTH routes, so the additive state is reported rather than
    // normalised away. Checked for each flag separately: a rewrite that handled
    // `accept_open_targeted` and left `claim_open_pool` on the old wording would pass a one-flag
    // test.
    //
    // RED ON REVERT: reinstate the `allowlist_populated() && open_surface_configured()` INERT branch
    // in `check_seat_reachability` — the status drops to Warn and the detail says INERT.
    #[test]
    fn seat_reachability_reports_a_list_and_an_open_route_as_both_in_effect() {
        for (open_pool, open_targeted, expected_route) in [
            (false, true, "targeted offers from buyers it has not named"),
            (true, false, "OPEN-POOL jobs"),
        ] {
            let check = checks::check_seat_reachability(checks::SeatExposure {
                open_pool,
                open_targeted,
                named_buyers: 2,
                unusable_buyers: 0,
            });
            assert_eq!(check.status, Status::Pass, "{}", check.render());
            assert!(
                !check.detail.contains("INERT"),
                "#923: an open route beside a list is not inert, and calling it inert hides live \
                 stranger admission:\n{}",
                check.render()
            );
            assert!(
                check.detail.contains("2 named buyer(s)") && check.detail.contains(expected_route),
                "the operator must be told BOTH routes are in effect:\n{}",
                check.render()
            );
        }
        // The foil: identical config WITHOUT an inert flag is a clean pass, so the warning is
        // attributable to the combination rather than to having an allowlist at all.
        assert_eq!(
            checks::check_seat_reachability(checks::SeatExposure {
                named_buyers: 2,
                ..checks::SeatExposure::CLOSED
            })
            .status,
            Status::Pass,
            "an allowlist alone is a perfectly good configuration"
        );
    }

    // ③ INVALID-ONLY. The reported hazard: an entry that can never match reads as a working route,
    // so the seat reports `reachable: 1 named buyer` and claims nothing for the rest of its life.
    #[test]
    fn seat_reachability_refuses_an_allowlist_that_can_never_match() {
        let check = checks::check_seat_reachability(checks::SeatExposure {
            named_buyers: 0,
            unusable_buyers: 1,
            ..checks::SeatExposure::CLOSED
        });
        assert_eq!(
            check.status,
            Status::Warn,
            "a list of entries that match nobody is a seat that can claim nothing:\n{}",
            check.render()
        );
        // ⛔ THE DISCRIMINATOR, AND THE REASON THE OLD ASSERTION COULD NOT BE ONE. This entry
        // satisfies every rule the previous message stated — 64 characters, lowercase, hex — and is
        // refused anyway, so `contains("64 lowercase hex")` stayed green on a message that hands
        // this operator a correction their own input already passes.
        let curve_rejected = "0123456789abcdef".repeat(4);
        assert!(
            maxplayer_core::home::buyer_pubkey_is_wire_shaped(&curve_rejected),
            "precondition: `{curve_rejected}` must be SHAPE-valid, or a shape-only message would be \
             a correct explanation for it and this asserts nothing"
        );
        assert!(
            !maxplayer_core::home::buyer_pubkey_is_reachable(&curve_rejected),
            "precondition: `{curve_rejected}` must be refused for its CURVE, not its shape"
        );
        // Pinned twice on purpose: the first fails if this site re-inlines its own copy, the second
        // fails if the shared constant is weakened back to shape-only. Either alone leaves one of
        // the two ways this regressed still open.
        assert!(
            check.render().contains(maxplayer_core::home::USABLE_BUYER_ENTRY),
            "the guidance must read the SHARED criterion, not a local copy:\n{}",
            check.render()
        );
        assert!(
            check.render().contains("secp256k1"),
            "the guidance must name the criterion that actually rejects `{curve_rejected}`, not \
             only the shape it satisfies:\n{}",
            check.render()
        );
    }

    // ③ MIXED, asserted independently: one usable entry among malformed ones IS a route in, so this
    // must pass. Folded into the test above it would share an assertion path and the runner would
    // stop before reaching whichever case ran second.
    #[test]
    fn seat_reachability_counts_only_the_usable_allowlist_entries() {
        let check = checks::check_seat_reachability(checks::SeatExposure {
            named_buyers: 1,
            unusable_buyers: 2,
            ..checks::SeatExposure::CLOSED
        });
        assert_eq!(check.status, Status::Pass, "{}", check.render());
        assert!(
            check.detail.contains("1 named buyer"),
            "the count must report the entries that can actually match, not the list length:\n{}",
            check.detail
        );
    }

    #[test]
    fn containment_model_guarantee_clauses_are_the_specified_wording() {
        use crate::sandbox_probe::ContainmentModel;

        assert_eq!(
            ContainmentModel::AllowList.guarantee_clause(),
            "assumed allow-list for this platform: unprobed paths fail closed"
        );
        assert_eq!(
            ContainmentModel::DenyList.guarantee_clause(),
            "assumed deny-list for this platform: probed paths only — unlisted paths remain reachable"
        );
    }

    // Docker-in-docker is the ONE docker misconfiguration that does not fail at spawn: the per-job
    // bind mount is resolved by the host daemon, docker creates the missing source as an empty dir,
    // and the job delivers an empty tree a buyer has already paid for. Every other docker fault
    // ENOENTs loudly, so this is the one the gate has to catch by reasoning rather than by trying.
    // Delete the `container` branch in `check_sandbox_launcher_in` and this goes red.
    #[cfg(feature = "wallet")]
    #[test]
    fn docker_mode_is_refused_when_the_seller_is_itself_containerized() {
        use maxplayer_core::home::{SandboxConfig, SandboxMode};

        let docker = || {
            Some(SandboxConfig {
                mode: SandboxMode::Docker,
                launcher: Vec::new(),
                image: Some("maxplayer-sandbox:latest".into()),
                forward_env: Vec::new(),
                runtime: None,
                ..Default::default()
            })
        };

        let inside = checks::check_sandbox_launcher_in(docker(), Some("/.dockerenv"));
        assert_eq!(
            inside.status,
            Status::Fail,
            "a containerized seller must not advertise mode=docker: {}",
            inside.render()
        );
        assert!(
            inside.detail.contains("EMPTY"),
            "the refusal must name the SILENT outcome (an empty delivery), not just a bad mount: {}",
            inside.detail
        );
        assert!(
            inside.render().contains("fix:"),
            "a FAIL must carry a fix hint"
        );

        // Off the host-in-a-container path the same config is judged only on whether docker resolves.
        // Without this, a check that always failed would satisfy the assertions above.
        let outside = checks::check_sandbox_launcher_in(docker(), None);
        assert!(
            !outside.detail.contains("ITSELF running"),
            "a seller on the host must never be refused for being containerized: {}",
            outside.detail
        );
    }

    // #647 P2: every KNOWN credential var is contained, so an OAuth/api-key seat passes; only an
    // operator-added forward_env var the daemon cannot recognize is WARNed as possibly-uncontained.
    #[cfg(feature = "wallet")]
    #[test]
    fn docker_operator_forwarded_var_warns_that_it_is_uncontained() {
        use maxplayer_core::home::{SandboxConfig, SandboxMode};
        let docker = |forward_env: Vec<String>| {
            Some(SandboxConfig {
                mode: SandboxMode::Docker,
                launcher: Vec::new(),
                image: Some("maxplayer-sandbox:latest".into()),
                forward_env,
                runtime: None,
                ..Default::default()
            })
        };
        // An operator-added var that is set: named, advisory (never a boot-block).
        let cfg = docker(vec!["MY_AGENT_TOKEN".into()]);
        let set = |key: &str| (key == "MY_AGENT_TOKEN").then(|| "operator-secret".to_owned());
        let warned = checks::check_sandbox_credential_containment_in(cfg, set);
        assert_eq!(warned.status, Status::Warn, "{}", warned.render());
        assert_ne!(warned.status, Status::Fail, "advisory: {}", warned.render());
        assert!(
            warned.detail.contains("MY_AGENT_TOKEN") && warned.detail.contains("UNCONTAINED"),
            "must name the operator var: {}",
            warned.detail
        );

        // A known credential (now contained) is NOT flagged, even when set.
        let contained_env = |key: &str| (key == "CLAUDE_CODE_OAUTH_TOKEN").then(|| "oauth-real".to_owned());
        assert_eq!(
            checks::check_sandbox_credential_containment_in(docker(Vec::new()), contained_env).status,
            Status::Pass,
            "a contained credential must not be flagged",
        );
        // A non-docker seat forwards nothing into a container ⇒ Pass regardless of the environment.
        assert_eq!(
            checks::check_sandbox_credential_containment_in(None, |_| Some("set".to_owned())).status,
            Status::Pass,
        );
    }

    // #797: the three states a docker seat can be in are indistinguishable from inside a job, so the
    // operator is the only one who can be told. Every branch asserted, including the one that must
    // NOT claim containment: a configured network denies nothing on its own.
    #[test]
    fn doctor_sandbox_egress_warns_until_the_rules_are_actually_installed() {
        use maxplayer_core::home::{SandboxConfig, SandboxMode};
        let docker = |network: Option<&str>| {
            Some(SandboxConfig {
                mode: SandboxMode::Docker,
                image: Some("maxplayer-sandbox:latest".into()),
                network: network.map(str::to_owned),
                ..Default::default()
            })
        };

        // No dedicated network ⇒ the job runs on the default bridge and reaches the LAN. Reported,
        // not blocked: requiring it would turn every existing docker seat red on upgrade.
        let bare = checks::check_sandbox_egress_in(docker(None), |_| Ok(true));
        assert_eq!(bare.status, Status::Warn, "{}", bare.render());
        assert!(
            bare.detail.contains("LAN") && bare.render().contains("[sandbox] network"),
            "must name the exposure and the config key that fixes it: {}",
            bare.render()
        );
        assert!(
            !bare.render().contains("sandbox-net"),
            "there is no host-side command to run any more; a remedy naming one sends the operator \
             to a subcommand that does not exist: {}",
            bare.render()
        );

        // Network NAMED but absent. Note the direction: containment fails closed, so this is not "a
        // job escapes", it is "no job starts". The message must not read as an exposure.
        let missing = checks::check_sandbox_egress_in(docker(Some("sbx")), |_| Ok(false));
        assert_eq!(missing.status, Status::Warn, "{}", missing.render());
        assert!(
            missing.detail.contains("no such docker network") && missing.detail.contains("FAIL"),
            "must say jobs will fail, not that they run uncontained: {}",
            missing.detail
        );
        assert!(
            missing.render().contains("docker network create sbx"),
            "the remedy must name the network it wants created: {}",
            missing.render()
        );

        // Could not ask docker — distinct from "absent", and deliberately NOT a Fail. An instrument
        // limit rather than a measured unsafe state; failing it would make a doctor run red whenever
        // the daemon is merely asleep and teach operators to skip the row.
        let unreadable = checks::check_sandbox_egress_in(docker(Some("sbx")), |_| Err(()));
        assert_eq!(unreadable.status, Status::Warn, "{}", unreadable.render());
        assert!(
            unreadable.detail.contains("could not be asked") && unreadable.detail.contains("UNVERIFIED"),
            "must say it could not look, not that nothing is there: {}",
            unreadable.detail
        );

        // Network present ⇒ Pass, and the wording must stay a capability claim. Containment is
        // established by a LAUNCH; nothing this check can see proves a job is contained right now.
        let ready = checks::check_sandbox_egress_in(docker(Some("sbx")), |_| Ok(true));
        assert_eq!(ready.status, Status::Pass, "{}", ready.render());
        assert!(
            ready.detail.contains("network namespace") && ready.detail.contains("rules"),
            "a pass must name where the rules go and that there are some: {}",
            ready.detail
        );
        assert!(
            !ready.detail.contains("0 rules"),
            "an empty plan applies perfectly and contains nothing — it must never read as a pass: {}",
            ready.detail
        );

        // The probe is asked about the CONFIGURED network, not some other string. Without this the
        // check could report on a network the seat does not use.
        let asked = std::cell::RefCell::new(Vec::new());
        let _ = checks::check_sandbox_egress_in(docker(Some("sbx")), |name| {
            asked.borrow_mut().push(name.to_owned());
            Ok(true)
        });
        assert_eq!(asked.into_inner(), vec!["sbx".to_owned()]);

        // A host executor has no container to contain ⇒ no spurious warning, whatever docker says.
        // Without this the check would nag every launcher-mode seat forever.
        assert_eq!(
            checks::check_sandbox_egress_in(None, |_| Ok(false)).status,
            Status::Pass,
        );
        assert_eq!(
            checks::check_sandbox_egress_in(Some(contained_probe_launcher()), |_| Ok(false)).status,
            Status::Pass,
        );
        // ADVISORY, NEVER BLOCKING — asserted as its own property below, not left implied by the
        // severity map, because "does this refuse to boot" is the thing that was ruled on twice and
        // it is the thing a future edit is most likely to change by accident.
        //
        // History kept deliberately, because both rulings were reasoned and a reader deserves both.
        // This block originally asserted advisory ("turning a working docker seat red on upgrade is a
        // behaviour change, not a doctor's call"). It was escalated to Fail for every docker seat on
        // 2026-08-18, on the premise that a job is a stranger's code whether or not the seat chose its
        // counterparty — that premise STILL STANDS and is not withdrawn. It was returned to advisory
        // the same day because the rules were installed by a manual root command with no packaging
        // that survived a reboot: a gate cannot demand a condition the operator has no automated way
        // to hold. So the order was automate first, then require.
        //
        // ⚠ THAT PRECONDITION HAS NOW CHANGED, AND THE DECISION SHOULD BE REVISITED DELIBERATELY
        // RATHER THAN DRIFT: containment is established automatically at launch and needs no root
        // command and nothing that survives a reboot, so "the operator cannot hold this condition" no
        // longer applies. What remains is only upgrade compatibility — an existing seat with no
        // `[sandbox] network` would go red. Requiring it is a behaviour change and therefore petar's
        // call, not something to be smuggled in by editing a severity.
        //
        // The whole severity map stays in one place so the policy is readable without tracing three
        // branches.
        for (state, expected) in [
            (Ok(true), Status::Pass),
            (Ok(false), Status::Warn),
            (Err(()), Status::Warn),
        ] {
            let check = checks::check_sandbox_egress_in(docker(Some("sbx")), |_| state);
            assert_eq!(
                check.status, expected,
                "docker seat, network probe returned {state:?}",
            );
            assert_ne!(
                check.status,
                Status::Fail,
                "this check must not block boot while containment is opt-in — network probe \
                 returned {state:?}: {}",
                check.render(),
            );
        }
        // And the same property on the arm with no dedicated network at all, which is the state every
        // existing docker seat is in on upgrade.
        assert_ne!(
            checks::check_sandbox_egress_in(docker(None), |_| Ok(true)).status,
            Status::Fail,
            "an unconfigured docker seat must not be blocked from booting",
        );
    }

    // RED-PROVE (verdict F2): doctor must describe the plan LAUNCHES install, not the raw config
    // vector. A launch resolves `[sandbox] dns_servers` through `sandbox_dns::from_config`, which
    // trims, drops blanks, canonicalises and de-duplicates; doctor reading the raw list claimed
    // four port-53 rules for `["1.1.1.1", "1.1.1.1"]` where two are installed, and claimed a named
    // resolver for `[" "]` where the launch performs host discovery instead.
    //
    // Asserted as a RELATION between doctor's number and the canonical resolver set rather than
    // against hard-coded totals, so the test keeps meaning if the base policy gains a rule.
    #[test]
    fn doctor_counts_the_canonical_resolvers_a_launch_installs_not_the_raw_config_list() {
        use maxplayer_core::home::{SandboxConfig, SandboxMode};

        let seat = |resolvers: &[&str]| {
            Some(SandboxConfig {
                mode: SandboxMode::Docker,
                image: Some("maxplayer-sandbox:latest".into()),
                network: Some("sbx".into()),
                dns_servers: resolvers.iter().map(|value| (*value).to_string()).collect(),
                ..Default::default()
            })
        };
        // The rule total out of the pass sentence, in either spelling. Panics rather than returning
        // an option: a pass that stopped naming a number is itself the regression.
        let rules_reported = |detail: &str| -> usize {
            let tail = detail
                .split_once("renders ")
                .unwrap_or_else(|| panic!("a pass must state what the policy renders: {detail}"))
                .1;
            let tail = tail.strip_prefix("AT LEAST ").unwrap_or(tail);
            tail.split_whitespace()
                .next()
                .and_then(|number| number.parse().ok())
                .unwrap_or_else(|| panic!("a pass must state a rule COUNT: {detail}"))
        };
        let reported = |resolvers: &[&str]| -> usize {
            let check = checks::check_sandbox_egress_in(seat(resolvers), |_| Ok(true));
            assert_eq!(check.status, Status::Pass, "{}", check.render());
            rules_reported(&check.detail)
        };

        // The floor: no resolver named at all. Every case below is measured against this, and one
        // resolver is worth exactly one udp plus one tcp rule.
        let floor = reported(&[]);
        let one = reported(&["1.1.1.1"]);
        assert_eq!(
            one,
            floor + 2,
            "one resolver is one udp and one tcp port-53 rule",
        );

        // F2's first counterexample. The raw list has two entries; the launch installs one
        // resolver's rules, so doctor must say so too.
        assert_eq!(
            reported(&["1.1.1.1", "1.1.1.1"]),
            one,
            "a repeated resolver is ONE resolver at launch — de-duplicated by \
             `sandbox_dns::from_config` — so doctor must not double its rules",
        );
        assert_eq!(
            reported(&["", "1.1.1.1", "   "]),
            one,
            "blank entries are not resolvers; a launch drops them before rendering any rule",
        );
        assert_eq!(
            reported(&["2001:db8::1", "2001:0db8:0000:0000:0000:0000:0000:0001"]),
            one,
            "two spellings of one IPv6 address canonicalise to one resolver at launch",
        );
        assert_eq!(
            reported(&["1.1.1.1", "2001:db8::1"]),
            floor + 4,
            "two distinct resolvers, one per family, are two pairs of rules",
        );

        // F2's second counterexample: whitespace-only is NOT a named resolver. The launch discovers
        // the host's upstreams, so the number doctor prints is a floor and must say so — including
        // that this check did not run that discovery.
        let whitespace = checks::check_sandbox_egress_in(seat(&[" "]), |_| Ok(true));
        assert_eq!(whitespace.status, Status::Pass, "{}", whitespace.render());
        assert_eq!(
            rules_reported(&whitespace.detail),
            floor,
            "a whitespace-only entry names no resolver, so the count is the discovery floor",
        );
        assert!(
            whitespace.detail.contains("AT LEAST")
                && whitespace.detail.contains("UNVERIFIED")
                && whitespace.detail.contains("discovers"),
            "the unconfigured case must read as an UNVERIFIED floor with discovery at launch, not \
             as a certified plan: {}",
            whitespace.detail
        );
        let unconfigured = checks::check_sandbox_egress_in(seat(&[]), |_| Ok(true));
        assert!(
            unconfigured.detail.contains("AT LEAST") && unconfigured.detail.contains("UNVERIFIED"),
            "same wording for an empty list as for a blank one — they are the same state: {}",
            unconfigured.detail
        );
        assert!(
            !unconfigured.detail.contains("resolver(s) `[sandbox] dns_servers` resolves to"),
            "an unconfigured seat must not claim a named resolver count: {}",
            unconfigured.detail
        );
        // And the configured case must NOT read as a floor: it is the exact set launches install.
        let configured = checks::check_sandbox_egress_in(seat(&["1.1.1.1"]), |_| Ok(true));
        assert!(
            !configured.detail.contains("AT LEAST") && configured.detail.contains("canonical"),
            "a configured seat's count is exact and is the canonical set, not a floor: {}",
            configured.detail
        );

        // Unusable resolvers never reach a count at all: config resolution refuses them, and the
        // launcher check is the row that reports it. Doctor must not invent a plan for a config no
        // job can run — nor claim DNS readiness from any of this.
        for refused in ["127.0.0.53", "169.254.169.254", "dns.example.com"] {
            let check = checks::check_sandbox_egress_in(seat(&[refused]), |_| Ok(true));
            assert_eq!(
                check.detail, "no resolvable docker executor",
                "`{refused}` must not resolve to a policy, so this row defers to the launcher \
                 check: {}",
                check.render()
            );
        }
    }

    // RED-PROVE (#792 phase 3): an absent docker sandbox image is flagged with the ACTIONABLE
    // `docker pull <ref>` command, not a raw failure — the operator can act without reading source.
    // A present image passes; a pullable one warns and still prints the pre-pull command.
    #[test]
    fn doctor_sandbox_image_flags_absence_with_pull_command() {
        use checks::ImageAvailability;
        let image = "ghcr.io/makeprisms/maxplayer-sandbox:v9.9.9";
        let pull = format!("docker pull {image}");

        let absent = checks::fold_sandbox_image(image, ImageAvailability::Absent);
        assert_eq!(absent.status, Status::Fail, "an absent image must FAIL: {}", absent.render());
        assert!(
            absent.render().contains(&pull),
            "an absent image must print the exact `{pull}` command: {}",
            absent.render()
        );

        let present = checks::fold_sandbox_image(image, ImageAvailability::Present);
        assert_eq!(present.status, Status::Pass, "a present image must PASS: {}", present.render());

        let pullable = checks::fold_sandbox_image(image, ImageAvailability::Pullable);
        assert_eq!(pullable.status, Status::Warn, "a pullable image WARNs: {}", pullable.render());
        assert!(
            pullable.render().contains(&pull),
            "a pullable image must still offer the pre-pull command: {}",
            pullable.render()
        );
    }

    // RED-PROVE: the image probe must be BOUNDED. Before this, `docker_probe_ok` called
    // `Command::status()`, which waits forever — so a docker CLI that never returns (Docker Desktop's
    // default `credsStore` shelling out to a credential helper that waits on a keychain prompt)
    // hung `doctor` with no output and no way out.
    //
    // The assertion is on ELAPSED TIME, not just the returned variant: a `TimedOut` that arrives after
    // the caller has already waited forever is not a fix. Widen the timeout and this reddens.
    #[test]
    fn doctor_bounds_a_probe_that_never_returns() {
        use std::time::{Duration, Instant};

        let mut command = std::process::Command::new("sleep");
        command.arg("60");

        let started = Instant::now();
        let outcome = checks::run_bounded(&mut command, Duration::from_millis(300));
        let elapsed = started.elapsed();

        assert_eq!(
            outcome,
            checks::ProbeOutcome::TimedOut,
            "a child still running at the deadline must be reported as TimedOut, not as a failure \
             that reads like an answer about the image"
        );
        assert!(
            elapsed < Duration::from_secs(5),
            "the probe must RETURN at its deadline — waited {elapsed:?} for a 300ms bound"
        );
    }

    // A bound is only useful if the ordinary answers still come back, so this is the positive control
    // for the test above: without it, `run_bounded` could return TimedOut unconditionally and pass.
    #[test]
    fn doctor_bounded_probe_still_reports_success_and_failure() {
        use std::time::Duration;

        let mut ok = std::process::Command::new("true");
        assert_eq!(
            checks::run_bounded(&mut ok, Duration::from_secs(10)),
            checks::ProbeOutcome::Ok,
            "a command that exits 0 must report Ok"
        );

        let mut bad = std::process::Command::new("false");
        assert_eq!(
            checks::run_bounded(&mut bad, Duration::from_secs(10)),
            checks::ProbeOutcome::Failed,
            "a command that exits non-zero must report Failed"
        );

        let mut missing = std::process::Command::new("maxplayer-no-such-binary-exists");
        assert_eq!(
            checks::run_bounded(&mut missing, Duration::from_secs(10)),
            checks::ProbeOutcome::Failed,
            "a command that cannot be spawned must report Failed, never TimedOut"
        );
    }

    // The runsc-sessions check's `docker info` read is bounded like the image probes: a daemon that
    // never answers returns at the deadline as an `Err` (which closes the gate, WARN) instead of
    // hanging `doctor` and the seller's boot readiness gate. Positive controls: stdout comes back,
    // and a non-zero exit is an `Err`.
    #[test]
    fn doctor_runsc_runtimes_read_is_bounded_and_returns_stdout() {
        use std::time::{Duration, Instant};

        let mut hung = std::process::Command::new("sleep");
        hung.arg("60");
        let started = Instant::now();
        let read = checks::read_stdout_bounded(&mut hung, Duration::from_millis(300));
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the read must RETURN at its deadline — waited {:?}",
            started.elapsed()
        );
        assert!(
            matches!(&read, Err(error) if error.contains("did not answer within")),
            "{read:?}"
        );

        let mut echo = std::process::Command::new("echo");
        echo.arg(r#"{"runsc":{"path":"/usr/bin/runsc"}}"#);
        assert_eq!(
            checks::read_stdout_bounded(&mut echo, Duration::from_secs(10))
                .expect("stdout")
                .trim(),
            r#"{"runsc":{"path":"/usr/bin/runsc"}}"#
        );

        let mut bad = std::process::Command::new("false");
        assert!(checks::read_stdout_bounded(&mut bad, Duration::from_secs(10)).is_err());
    }

    // RED-PROVE: a timed-out probe must NOT be folded into `Absent`. `Absent` says the registry was
    // reached and did not have the image, which sends the operator after a publish/auth problem that
    // may not exist. A probe that never returned learned nothing, so it WARNs and names the command
    // that hung.
    #[test]
    fn doctor_sandbox_image_timeout_is_not_reported_as_absent() {
        use checks::ImageAvailability;
        let image = "ghcr.io/makeprisms/maxplayer-sandbox:v9.9.9";

        let stuck =
            checks::fold_sandbox_image(image, ImageAvailability::Indeterminate("docker manifest inspect"));
        let rendered = stuck.render();

        assert_eq!(
            stuck.status,
            Status::Warn,
            "an unfinished probe must WARN, never FAIL as though the registry answered: {rendered}"
        );
        assert!(
            rendered.contains("docker manifest inspect"),
            "the verdict must name the command that hung: {rendered}"
        );
        assert!(
            !rendered.contains("could not be reached in the registry"),
            "a timeout must not borrow the ABSENT wording — nothing was ever asked: {rendered}"
        );
    }

    // RED-PROVE (#796): the below-floor path must SPEAK. A version check whose failure mode is silence
    // is worse than no check at all, so this asserts the TEXT an exposed operator actually reads — the
    // version, the floor, the syscalls and the fix — never merely a status enum.
    #[test]
    fn doctor_engine_floor_below_the_floor_names_the_exposure_and_the_fix() {
        use checks::{EngineProbe, EngineVersion};
        let below =
            EngineProbe::Reported(EngineVersion::parse("24.0.9").expect("'24.0.9' must parse"));

        // A seat strangers can reach executes code they posted, so the finding blocks boot — the same
        // exposure split check_home_permissions and check_sandbox_containment apply. The bool is
        // `serves_strangers`: EITHER open surface sets it, not open-pool claiming alone.
        let serves_strangers = checks::fold_sandbox_engine_floor(&below, None, true);
        let rendered = serves_strangers.render();
        assert_eq!(
            serves_strangers.status,
            Status::Fail,
            "a seat strangers can reach, below the floor, must FAIL: {rendered}"
        );
        for needle in ["24.0.9", "25.0.0", "io_uring_setup", "BELOW"] {
            assert!(rendered.contains(needle), "below-floor text must name '{needle}': {rendered}");
        }
        assert!(
            rendered.contains("upgrade the Docker Engine to 25.0.0"),
            "below-floor text must carry the actionable fix, not just the finding: {rendered}"
        );

        // A seat reachable only by the buyers its operator NAMED chose its counterparties, so the same
        // finding is advisory there. ⛔Not "targeted-only": a seat with `accept_open_targeted` takes
        // targeted offers from buyers it never named and is escalated with the open-pool case.
        let named_buyers_only = checks::fold_sandbox_engine_floor(&below, None, false);
        assert_eq!(
            named_buyers_only.status,
            Status::Warn,
            "a seat only its named buyers can reach, below the floor, WARNs: {}",
            named_buyers_only.render()
        );
    }

    // The comparison is `>=`, so the floor itself must PASS. An off-by-one here would flag every
    // correctly-upgraded seat and teach operators to ignore this check — the failure mode that makes a
    // real warning invisible later.
    #[test]
    fn doctor_engine_floor_passes_at_and_above_the_floor() {
        use checks::{EngineProbe, EngineVersion};
        for version in ["25.0.0", "25.0.3", "26.1.4", "28.0.1"] {
            let probe =
                EngineProbe::Reported(EngineVersion::parse(version).expect("version must parse"));
            let check = checks::fold_sandbox_engine_floor(&probe, None, true);
            assert_eq!(
                check.status,
                Status::Pass,
                "Engine {version} is at or above the floor and must PASS: {}",
                check.render()
            );
        }
        // The nearest version below the floor still fails, so the boundary is exact in both directions.
        let just_below =
            EngineProbe::Reported(EngineVersion::parse("24.9.9").expect("'24.9.9' must parse"));
        assert_eq!(
            checks::fold_sandbox_engine_floor(&just_below, None, true).status,
            Status::Fail,
            "24.9.9 is below 25.0.0 and must still FAIL a seat strangers can reach"
        );
    }

    // An unreadable version must produce a VISIBLE unknown, never a quiet Pass. A silent Pass would
    // make this check quietest exactly when it has learned least, and an operator whose daemon is down
    // would read a clean gate as "my Engine is fine". It still never BLOCKS: an unreachable daemon is
    // the launcher and image checks' verdict, not this one's.
    #[test]
    fn doctor_engine_floor_reports_an_unreadable_version_instead_of_passing_silently() {
        let unknown = checks::EngineProbe::Unreadable("docker daemon did not answer".to_owned());
        let check = checks::fold_sandbox_engine_floor(&unknown, None, true);
        let rendered = check.render();
        assert_eq!(
            check.status,
            Status::Warn,
            "an unknown Engine version must WARN, never Pass: {rendered}"
        );
        assert!(
            rendered.contains("could not read the Docker Engine version"),
            "the WARN must say the version is unknown: {rendered}"
        );
        assert!(
            rendered.contains("docker daemon did not answer"),
            "the WARN must carry WHY it is unknown, so the operator knows what to fix: {rendered}"
        );
    }

    // Under gVisor the OCI seccomp profile is not applied at all, so the Engine default governs
    // nothing on a runsc seat. A controlled comparison: the SAME below-floor probe that FAILs above,
    // with the runtime as the only variable — so this proves the RUNTIME changed the verdict, not the
    // version.
    #[test]
    fn doctor_engine_floor_is_moot_under_runsc() {
        use checks::{EngineProbe, EngineVersion};
        let below =
            EngineProbe::Reported(EngineVersion::parse("24.0.9").expect("'24.0.9' must parse"));
        assert_eq!(
            checks::fold_sandbox_engine_floor(&below, None, true).status,
            Status::Fail,
            "control: the same Engine FAILs a seat strangers can reach under the default runtime"
        );

        let under_gvisor = checks::fold_sandbox_engine_floor(&below, Some("runsc"), true);
        assert_eq!(
            under_gvisor.status,
            Status::Pass,
            "runsc ignores the OCI seccomp profile, so the Engine floor does not govern: {}",
            under_gvisor.render()
        );

        // Only gVisor replaces the syscall filter. Sysbox and friends still take the Engine's OCI
        // profile, so naming any non-default runtime must NOT clear the finding.
        assert_eq!(
            checks::fold_sandbox_engine_floor(&below, Some("sysbox-runc"), true).status,
            Status::Fail,
            "a non-gVisor runtime still applies the OCI profile and stays exposed"
        );
    }

    /// Session jobs §5.6: doctor reports the seller's gate verdict — PASS with `--overlay2=none`;
    /// FAIL (blocks the seller boot) with the exact daemon.json fix when docker shows the flag
    /// missing (absent, other args only, another overlay value, no `runsc` registered); WARN when
    /// docker cannot confirm (unreadable, unparseable) — and never asks docker on a seat the gate
    /// does not apply to.
    #[test]
    fn doctor_runsc_sessions_reports_the_gate_verdict() {
        use checks::check_sandbox_runsc_sessions_with;
        use maxplayer_core::home::{SandboxConfig, SandboxMode, SessionsConfig};
        // Both the FAIL and the WARN row say what `enabled = false` would cost, in full.
        const FALSE_COSTS: &str = "also stops hook agents in this home from taking follow-up turns \
                                   and removes the buyer's reply tool";
        let on = SessionsConfig {
            enabled: Some(true),
            ..Default::default()
        };
        let runsc = SandboxConfig {
            mode: SandboxMode::Docker,
            runtime: Some("runsc".into()),
            container_delivery: Some(true),
            ..Default::default()
        };
        let reported = |json: &'static str| {
            check_sandbox_runsc_sessions_with(Some(runsc.clone()), on.clone(), move || {
                Ok(json.to_owned())
            })
        };
        let open =
            reported(r#"{"runsc":{"path":"/usr/bin/runsc","runtimeArgs":["--overlay2=none"]}}"#);
        assert_eq!(open.status, Status::Pass, "{}", open.render());

        let absent = reported(r#"{"runsc":{"path":"/usr/bin/runsc"}}"#);
        assert_eq!(
            absent.status,
            Status::Fail,
            "sessions on + flag missing blocks boot: {}",
            absent.render()
        );
        let rendered = absent.render();
        assert!(
            rendered.contains("cannot keep a session past turn 1"),
            "{rendered}"
        );
        assert!(
            rendered.contains("remove enabled = true from [sessions] to run single-turn only"),
            "names the other way out, which keeps hook sessions: {rendered}"
        );
        assert!(
            rendered.contains(FALSE_COSTS),
            "says what false would cost: {rendered}"
        );
        assert!(
            rendered.contains(
                r#""runsc": {"path": "/usr/bin/runsc", "runtimeArgs": ["--overlay2=none"]}"#
            ),
            "the exact daemon.json fix, runtime named runsc: {rendered}"
        );
        assert!(
            rendered.contains("restart docker (this stops running containers)"),
            "{rendered}"
        );
        assert!(
            rendered.contains("(fix: sudo -- /usr/bin/runsc install -- --overlay2=none # "),
            "one-liner with the seat's own path: {rendered}"
        );
        assert!(
            rendered.contains("maxplayer skill show debug-selling"),
            "guide link: {rendered}"
        );

        for json in [
            r#"{"runsc":{"path":"/usr/bin/runsc","runtimeArgs":["--platform=systrap"]}}"#,
            r#"{"runsc":{"path":"/usr/bin/runsc","runtimeArgs":["--overlay2=root:memory"]}}"#,
            r#"{"runc":{"path":"runc"}}"#,
        ] {
            let check = reported(json);
            assert_eq!(check.status, Status::Fail, "{json}: {}", check.render());
        }

        // Sessions on only because `enabled` is unset (the default): the same misconfigured verdicts
        // WARN instead of FAIL, so upgrading a runsc seat without the flag never blocks its boot. It
        // still probes, still names the fix, and still advertises no session.
        for json in [
            r#"{"runsc":{"path":"/usr/bin/runsc"}}"#,
            r#"{"runsc":{"path":"/usr/bin/runsc","runtimeArgs":["--overlay2=root:memory"]}}"#,
            r#"{"runc":{"path":"runc"}}"#,
        ] {
            let mut probed = false;
            let check = check_sandbox_runsc_sessions_with(
                Some(runsc.clone()),
                SessionsConfig::default(),
                || {
                    probed = true;
                    Ok(json.to_owned())
                },
            );
            assert!(probed, "{json}: unset enabled still probes docker");
            assert_eq!(check.status, Status::Warn, "{json}: {}", check.render());
            let rendered = check.render();
            assert!(rendered.contains("single-turn jobs continue"), "{rendered}");
            assert!(
                rendered.contains("Do not set [sessions] enabled = false to silence this"),
                "never offers turning sessions off as the fix: {rendered}"
            );
            assert!(rendered.contains(FALSE_COSTS), "{rendered}");
            assert!(
                rendered.contains("--overlay2=none"),
                "names the fix: {rendered}"
            );
        }
        let unset_open = check_sandbox_runsc_sessions_with(
            Some(runsc.clone()),
            SessionsConfig::default(),
            || {
                Ok(
                    r#"{"runsc":{"path":"/usr/bin/runsc","runtimeArgs":["--overlay2=none"]}}"#
                        .into(),
                )
            },
        );
        assert_eq!(unset_open.status, Status::Pass, "{}", unset_open.render());
        // Docker could not confirm either way: a possible hiccup, so WARN (boot continues
        // single-turn and the heartbeat re-probes), never PASS.
        let unreadable = check_sandbox_runsc_sessions_with(Some(runsc.clone()), on.clone(), || {
            Err("docker daemon did not answer".into())
        });
        assert_eq!(
            unreadable.status,
            Status::Warn,
            "fail closed: {}",
            unreadable.render()
        );
        assert!(
            unreadable.render().contains("NOT advertised"),
            "{}",
            unreadable.render()
        );
        for json in ["not json", "", r#"{"runsc":"x"}"#, "[]"] {
            let check = reported(json);
            assert_eq!(check.status, Status::Warn, "{json:?}: {}", check.render());
        }

        // Out of scope: never probed, always Pass.
        let runc = SandboxConfig {
            runtime: None,
            ..runsc.clone()
        };
        for (sandbox, sessions) in [
            (Some(runc), on.clone()),
            (None, on.clone()),
            (
                Some(runsc.clone()),
                SessionsConfig {
                    enabled: Some(false),
                    ..Default::default()
                },
            ),
        ] {
            let mut probed = false;
            let check = check_sandbox_runsc_sessions_with(sandbox.clone(), sessions, || {
                probed = true;
                Err("would close".into())
            });
            assert_eq!(
                check.status,
                Status::Pass,
                "{sandbox:?}: {}",
                check.render()
            );
            assert!(!probed, "an out-of-scope seat never asks docker");
        }
    }

    // RED-PROVE (wiring, §5.6): the runsc sessions check sits in the ONE registry `maxplayer
    // doctor` and the seller boot gate both run. Asserts on the NAME, present under every verdict.
    #[cfg(feature = "wallet")]
    #[test]
    fn sandbox_runsc_sessions_check_is_wired_into_the_boot_gate() {
        use maxplayer_core::home::{SandboxConfig, SandboxMode};
        let tmp = std::env::temp_dir().join(format!(
            "maxplayer-doctor-runsc-sessions-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut home = resolve_doctor_home(Some(tmp.clone())).expect("bootstrap the home");
        home.config.sandbox = Some(SandboxConfig {
            mode: SandboxMode::Docker,
            image: Some("maxplayer-sandbox:test".into()),
            runtime: Some("runsc".into()),
            container_delivery: Some(true),
            ..Default::default()
        });
        home.config.sessions.enabled = Some(true);
        home.config.relay_url = "not-a-relay-url".into();
        home.config.accepted_mints = Vec::new();
        let results = run_checks(build_checks(&home, false));
        assert!(
            results
                .iter()
                .any(|check| check.name == "sandbox runsc sessions"),
            "build_checks must run the runsc sessions check; got: {:?}",
            results.iter().map(Check::render).collect::<Vec<_>>()
        );
        // Sessions on by default (`enabled` unset) run it too.
        home.config.sessions.enabled = None;
        let results = run_checks(build_checks(&home, false));
        assert!(
            results
                .iter()
                .any(|check| check.name == "sandbox runsc sessions"),
            "enabled unset must run the runsc sessions check too"
        );

        // Non-runsc seats (Petar, 15:33): the row is ABSENT — no new WARN/FAIL/PASS line, no docker
        // read — for an unset runtime, another runtime name, launcher mode, no sandbox, and a runsc
        // seat with sessions off.
        let docker = home.config.sandbox.clone().expect("set above");
        for (label, sandbox, sessions) in [
            (
                "runtime unset",
                Some(SandboxConfig {
                    runtime: None,
                    ..docker.clone()
                }),
                true,
            ),
            (
                "runtime runc",
                Some(SandboxConfig {
                    runtime: Some("runc".into()),
                    ..docker.clone()
                }),
                true,
            ),
            (
                "runtime sysbox-runc",
                Some(SandboxConfig {
                    runtime: Some("sysbox-runc".into()),
                    ..docker.clone()
                }),
                true,
            ),
            (
                "launcher mode",
                Some(SandboxConfig {
                    mode: SandboxMode::Launcher,
                    ..docker.clone()
                }),
                true,
            ),
            ("no sandbox", None, true),
            (
                "runsc, host delivery",
                Some(SandboxConfig {
                    container_delivery: Some(false),
                    ..docker.clone()
                }),
                true,
            ),
            ("runsc, sessions off", Some(docker.clone()), false),
        ] {
            home.config.sandbox = sandbox;
            home.config.sessions.enabled = Some(sessions);
            let results = run_checks(build_checks(&home, false));
            assert!(
                !results
                    .iter()
                    .any(|check| check.name == "sandbox runsc sessions"),
                "{label}: the runsc sessions row must be absent; got: {:?}",
                results.iter().map(Check::render).collect::<Vec<_>>()
            );
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }

    // `0.0.0` sorts BELOW the floor, so parsing an unrecognized string into it would report an
    // unreadable version as a confident "too old" — a wrong answer where the honest one is "unknown".
    #[test]
    fn doctor_engine_version_parse_keeps_unknown_distinct_from_zero() {
        use checks::EngineVersion;
        assert!(EngineVersion::parse("not-a-version").is_none(), "garbage must be unknown, not 0.0.0");
        assert!(EngineVersion::parse("").is_none(), "an empty report must be unknown");
        assert!(EngineVersion::parse("   ").is_none(), "a blank report must be unknown");

        // Vendor, distro and pre-release suffixes are common in the wild and must not defeat the
        // comparison: `24.0.7-ce` is still 24.0.7.
        assert_eq!(EngineVersion::parse("24.0.7-ce"), EngineVersion::parse("24.0.7"));
        assert_eq!(EngineVersion::parse("v25.0.3"), EngineVersion::parse("25.0.3"));
        assert_eq!(EngineVersion::parse("26.1.4+dfsg1"), EngineVersion::parse("26.1.4"));

        // A truncated report still orders correctly rather than collapsing to unknown.
        assert_eq!(EngineVersion::parse("25"), EngineVersion::parse("25.0.0"));
        assert!(EngineVersion::parse("25") > EngineVersion::parse("24.0.9"));
    }

    // RED-PROVE (wiring, #796): the Engine floor check must sit in the ONE registry that both
    // `maxplayer doctor` and the seller boot gate run — drop the `check_sandbox_engine_floor` push
    // from `build_checks` and this goes red. It asserts on the check's NAME, which is present under
    // every verdict (including "docker not resolvable"), so the test is deterministic on a box with no
    // docker rather than depending on whatever Engine this host happens to run.
    #[cfg(feature = "wallet")]
    #[test]
    fn sandbox_engine_floor_check_is_wired_into_the_boot_gate() {
        use maxplayer_core::home::{SandboxConfig, SandboxMode};
        let tmp = std::env::temp_dir().join(format!(
            "maxplayer-doctor-engine-796-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut home = resolve_doctor_home(Some(tmp.clone())).expect("bootstrap the home");
        home.config.sandbox = Some(SandboxConfig {
            mode: SandboxMode::Docker,
            launcher: Vec::new(),
            image: Some("maxplayer-sandbox:test".into()),
            forward_env: Vec::new(),
            runtime: None,
            // This check is about the engine floor, not egress: no dedicated network and no proxy
            // port range. Written out rather than `..Default::default()` so that adding another
            // sandbox field breaks this test and makes someone decide what it should be here.
            network: None,
            proxy_port_range: None,
            // No resolver named: this check reads the engine floor, and the resolver a job gets is
            // decided per launch.
            dns_servers: Vec::new(),
            // Decision for this test, per the note above: none. It asserts the engine-version floor,
            // and a file-sourced credential is a containment concern that would only add a second
            // reason for the check to move.
            file_credentials: Vec::new(),
            mcp_tools: Vec::new(),
            held_tools: Vec::new(),
            // Same decision and the same reason: a host ChatGPT session is a containment concern,
            // and reading one here would give the check a second reason to move.
            codex_chatgpt: None,
            harnesses: Default::default(),
            // ABSENT, with its two companion keys unset: where the delivery's git runs is a
            // delivery concern, and this check asserts the engine-version floor. Absent is what a
            // real docker seat has, so the check measures the seat as shipped — which since the
            // default moved means the container delivery path.
            container_delivery: None,
            container_delivery_token: None,
            container_delivery_token_cap_secs: None,
        });
        home.config.relay_url = "not-a-relay-url".into();
        home.config.accepted_mints = Vec::new();

        let results = run_checks(build_checks(&home, false));
        assert!(
            results.iter().any(|check| check.name == "sandbox engine floor"),
            "build_checks must run the sandbox engine floor check; got: {:?}",
            results.iter().map(Check::render).collect::<Vec<_>>()
        );

        std::fs::remove_dir_all(&tmp).ok();
    }


    // RED-PROVE (wiring): the relay token-policy row must sit in the ONE registry that both
    // `maxplayer doctor` and the seller boot gate run — drop the `check_relay_token_policy` push
    // from `build_checks` and this goes red. The seat has NO `[sandbox]` section, so it is on the
    // host delivery path: the row is answered from config alone and this test reads no network.
    #[cfg(feature = "wallet")]
    #[test]
    fn relay_token_policy_check_is_wired_into_the_boot_gate() {
        let tmp = std::env::temp_dir().join(format!(
            "maxplayer-doctor-token-policy-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut home = resolve_doctor_home(Some(tmp.clone())).expect("bootstrap the home");
        home.config.sandbox = None;
        home.config.relay_url = "not-a-relay-url".into();
        home.config.accepted_mints = Vec::new();

        let results = run_checks(build_checks(&home, false));
        let row = results
            .iter()
            .find(|check| check.name == "relay token policy")
            .unwrap_or_else(|| {
                panic!(
                    "build_checks must run the relay token policy check; got: {:?}",
                    results.iter().map(Check::render).collect::<Vec<_>>()
                )
            });
        assert_eq!(
            row.status,
            Status::Pass,
            "a seat with container delivery off must never fail this row: {}",
            row.detail
        );

        std::fs::remove_dir_all(&tmp).ok();
    }

    // A non-docker (or absent) [sandbox] has no image to check: a no-op Pass, never a spurious fault.
    #[test]
    fn doctor_sandbox_image_is_a_noop_without_docker_mode() {
        use maxplayer_core::home::{SandboxConfig, SandboxMode};
        assert_eq!(checks::check_sandbox_image(None).status, Status::Pass);
        let launcher = Some(SandboxConfig {
            mode: SandboxMode::Launcher,
            launcher: vec!["bwrap".into()],
            image: None,
            forward_env: Vec::new(),
            runtime: None,
            ..Default::default()
        });
        assert_eq!(checks::check_sandbox_image(launcher).status, Status::Pass);
    }

    // RED-PROVE (wiring): the sandbox IMAGE check must be part of the boot-gate registry, or a docker
    // seat boots with an unavailable image and stalls the first job. A docker seat with an image that
    // cannot exist locally or in the registry (bogus registry host) must surface a "sandbox image"
    // FAIL naming the pull command. Drop the `check_sandbox_image` push from `build_checks` → red.
    // Network-touch is bounded: the ref points at an unresolvable host, so `docker manifest inspect`
    // fails fast; the test is skipped where docker is not installed (nothing to probe).
    #[cfg(feature = "wallet")]
    #[test]
    fn sandbox_image_check_is_wired_into_the_boot_gate() {
        use maxplayer_core::home::{SandboxConfig, SandboxMode};
        if !checks::argv0_resolvable("docker") {
            return; // no docker on this host; the image probe is a no-op Pass — nothing to assert
        }
        let tmp = std::env::temp_dir().join(format!(
            "maxplayer-doctor-image-792-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut home = resolve_doctor_home(Some(tmp.clone())).expect("bootstrap the home");
        home.config.sandbox = Some(SandboxConfig {
            mode: SandboxMode::Docker,
            launcher: Vec::new(),
            image: Some("no-such-registry.invalid/nope:v0".into()),
            forward_env: Vec::new(),
            runtime: None,
            ..Default::default()
        });
        home.config.relay_url = "not-a-relay-url".into();
        home.config.accepted_mints = Vec::new();

        let results = run_checks(build_checks(&home, false));
        assert!(
            results.iter().any(|c| c.status == Status::Fail
                && c.detail.contains("no-such-registry.invalid/nope:v0")
                && c.render().contains("docker pull no-such-registry.invalid/nope:v0")),
            "build_checks must run the sandbox image check and FAIL with the pull command; got: {:?}",
            results.iter().map(Check::render).collect::<Vec<_>>()
        );

        std::fs::remove_dir_all(&tmp).ok();
    }

    // RED-PROVE (wiring): the sandbox launcher check must be part of the seller boot gate registry,
    // or a box with an unresolvable launcher boots and then fails EVERY job. Drop the
    // `check_sandbox_launcher` push from `build_checks` and this goes red — no boot-gate result names
    // the bogus launcher. Network-free: `relay_url` is unparseable (add_relay fails fast) and no mints
    // are configured (mint reachability folds without I/O), so only the sandbox verdict is exercised.
    #[cfg(feature = "wallet")]
    #[test]
    fn sandbox_launcher_check_is_wired_into_the_boot_gate() {
        use maxplayer_core::home::SandboxConfig;

        let tmp = std::env::temp_dir().join(format!(
            "maxplayer-doctor-sandbox-357-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut home = resolve_doctor_home(Some(tmp.clone())).expect("bootstrap the home");
        home.config.sandbox = Some(SandboxConfig {
            mode: maxplayer_core::home::SandboxMode::Launcher,
            launcher: vec!["definitely-not-a-real-binary-xyz".into()],
            image: None,
            forward_env: Vec::new(),
            runtime: None,
            ..Default::default()
        });
        home.config.relay_url = "not-a-relay-url".into();
        home.config.accepted_mints = Vec::new();

        let results = run_checks(build_checks(&home, false));
        assert!(
            results
                .iter()
                .any(|c| c.status == Status::Fail
                    && c.detail.contains("definitely-not-a-real-binary-xyz")),
            "build_checks must run the sandbox launcher check and FAIL on a bogus launcher; got: {:?}",
            results.iter().map(Check::render).collect::<Vec<_>>()
        );

        std::fs::remove_dir_all(&tmp).ok();
    }

    // ---- Issue #217: doctor's agent verdict must equal boot's registry verdict ----

    // A config where PATH-resolve (old doctor) and verbatim-resolve (boot) DISAGREE: an absolute
    // `agent_command` that boot uses verbatim (→ resolves), while the named preset's adapter is
    // absent from PATH (→ the old preset probe FAILed). Doctor must now report boot's PASS. Revert
    // to the preset/PATH check and doctor FAILs, so this assertion goes red.
    #[cfg(feature = "wallet")]
    #[test]
    fn doctor_agent_check_matches_boot_verdict_on_verbatim_command() {
        use maxplayer_core::home::{AgentPresetConfig, SellerConfig};
        use maxplayer_core::seller_agents;
        use std::collections::BTreeMap;

        // An existing file, used as an absolute agent_command — boot launches it verbatim.
        let existing = std::env::current_exe().expect("current exe exists");
        // A preset whose adapter is deliberately absent from PATH: the PATH-based resolver FAILs it.
        let mut presets = BTreeMap::new();
        presets.insert(
            "myabsent".to_owned(),
            AgentPresetConfig::acp(vec!["maxplayer-doctor-absent-adapter-x7q".to_owned()]),
        );

        let seller = SellerConfig {
            agent_command: vec![existing.to_string_lossy().into_owned()],
            rate_sats: 5,
            takes_no_payment: false,
            git_remote: "https://example.invalid/repo".into(),
            job_timeout_secs: None,
            agents: Vec::new(), // empty ⇒ boot uses fallback_registry (agent_command VERBATIM)
            claim_open_pool: false,
            accept_open_targeted: false,
            accept_offers_only_from: Vec::new(),
            offer_backfill_secs: 0,
            contribution_enabled: true,
            slots: 1,
            claim_award_timeout_secs: None,
            min_claim_remaining_secs: None,
        };

        // Boot's verdict: the registry the seller node actually boots with.
        let boot =
            seller_agents::resolve(&seller, &presets, maxplayer_core::agent_presets::AdapterHost::Host);
        assert!(boot.is_ok(), "boot resolves the verbatim agent_command");

        // Doctor must report the SAME verdict, not a FAIL derived from a PATH probe of the preset.
        let check = checks::check_agent_registry(
            Some(seller),
            presets,
            maxplayer_core::agent_presets::AdapterHost::Host,
        );
        assert_eq!(
            check.status,
            Status::Pass,
            "doctor must converge on boot's registry verdict, not a PATH-based preset probe: {}",
            check.render()
        );
    }

    // #470: doctor's agent leg is RESOLUTION-only, and its PASS must SAY so — a resolvable registry is
    // not a probe-verified one (rc.3 Bolty seat: doctor 8/8 PASS, then the real probe aborted under
    // Landlock). The loud label is the fix (Option B): executability is proven at the pre-advertise
    // probe, not here. Drop the disclaimer and a green doctor reads as a green probe again — this pins
    // it, so a future edit that silently restores the masquerade goes red.
    #[cfg(feature = "wallet")]
    #[test]
    fn doctor_agent_pass_is_labelled_resolution_only_not_probe_verified() {
        use maxplayer_core::home::SellerConfig;
        use std::collections::BTreeMap;

        // An existing file as an absolute agent_command resolves ⇒ a PASS with no degrade.
        let existing = std::env::current_exe().expect("current exe exists");
        let seller = SellerConfig {
            agent_command: vec![existing.to_string_lossy().into_owned()],
            rate_sats: 5,
            takes_no_payment: false,
            git_remote: "https://example.invalid/repo".into(),
            job_timeout_secs: None,
            agents: Vec::new(),
            claim_open_pool: false,
            accept_open_targeted: false,
            accept_offers_only_from: Vec::new(),
            offer_backfill_secs: 0,
            contribution_enabled: true,
            slots: 1,
            claim_award_timeout_secs: None,
            min_claim_remaining_secs: None,
        };

        let check = checks::check_agent_registry(
            Some(seller),
            BTreeMap::new(),
            maxplayer_core::agent_presets::AdapterHost::Host,
        );
        assert_eq!(
            check.status,
            Status::Pass,
            "a resolvable registry passes: {}",
            check.render()
        );
        let detail = check.detail.to_lowercase();
        assert!(
            detail.contains("resolution only"),
            "the agent PASS must announce it is resolution-only, not probe-verified: {}",
            check.render()
        );
        assert!(
            detail.contains("pre-advertise") && detail.contains("self-probe"),
            "the agent PASS must point at the pre-advertise self-probe as the executability authority: {}",
            check.render()
        );
    }

    // The inverse hazard #217 names: a config that RESOLVES on PATH but whose registry REFUSES must
    // read as FAIL, matching boot's refusal — never a green doctor over a seat that cannot boot.
    #[cfg(feature = "wallet")]
    #[test]
    fn doctor_agent_check_fails_when_boot_registry_refuses() {
        use maxplayer_core::home::SellerConfig;
        use maxplayer_core::seller_agents::{self, RegistryError};
        use std::collections::BTreeMap;

        // `agents` lists a preset that is neither built-in nor configured ⇒ every listed preset
        // fails to resolve ⇒ resolve → AllFailed (boot refuses). Deterministic: an unknown preset
        // name errors without any PATH lookup.
        let presets = BTreeMap::new();
        let seller = SellerConfig {
            agent_command: vec!["ignored-when-agents-listed".to_owned()],
            rate_sats: 5,
            takes_no_payment: false,
            git_remote: "https://example.invalid/repo".into(),
            job_timeout_secs: None,
            agents: vec!["ghostxyz-not-a-preset".to_owned()],
            claim_open_pool: false,
            accept_open_targeted: false,
            accept_offers_only_from: Vec::new(),
            offer_backfill_secs: 0,
            contribution_enabled: true,
            slots: 1,
            claim_award_timeout_secs: None,
            min_claim_remaining_secs: None,
        };

        let boot =
            seller_agents::resolve(&seller, &presets, maxplayer_core::agent_presets::AdapterHost::Host);
        assert!(
            matches!(boot, Err(RegistryError::AllFailed(_))),
            "boot must refuse a registry with no launchable harness"
        );
        let check = checks::check_agent_registry(
            Some(seller),
            presets,
            maxplayer_core::agent_presets::AdapterHost::Host,
        );
        assert_eq!(
            check.status,
            Status::Fail,
            "doctor must report boot's refusal as a FAIL: {}",
            check.render()
        );
    }

    // The mint gate answers "can I settle anywhere". It must Fail ONLY when every accepted mint is
    // down; a single degraded mint (with another reachable) is an advisory WARN, never a boot block.
    #[cfg(feature = "wallet")]
    #[test]
    fn mint_reachability_blocks_only_when_every_mint_is_down() {
        let ok = |u: &str| (u.to_owned(), Ok(()));
        let down = |u: &str| (u.to_owned(), Err("connection refused".to_owned()));

        // All reachable ⇒ Pass (boots).
        assert_eq!(
            checks::fold_mint_reachability(&[ok("https://a"), ok("https://b")]).status,
            Status::Pass,
        );
        // One of two down ⇒ Warn (degraded but can still settle — must NOT block boot).
        let partial = checks::fold_mint_reachability(&[ok("https://a"), down("https://b")]);
        assert_eq!(partial.status, Status::Warn, "single mint down must not block boot");
        assert!(partial.render().contains("https://b"), "names the degraded mint");
        // Every mint down ⇒ Fail (cannot settle anywhere — blocks boot).
        let all_down = checks::fold_mint_reachability(&[down("https://a"), down("https://b")]);
        assert_eq!(all_down.status, Status::Fail, "no reachable mint must block boot");
        // No accepted mints configured ⇒ Fail.
        let none = checks::fold_mint_reachability(&[]);
        assert_eq!(none.status, Status::Fail);
        // #595 (mints-are-mints): the remedy hint names the default mint but must not fork classes
        // or say "real". RED-ON-REVERT: re-adding ", a REAL mint" reds this.
        let hint = none.render();
        assert!(
            !hint.contains("REAL") && !hint.to_lowercase().contains("real mint"),
            "mint remedy hint must not fork mint classes / say 'real': {hint}"
        );
    }

    // The boot gate refuses (readiness_ok == false) iff some check FAILed; WARN alone still boots.
    #[test]
    fn readiness_refuses_on_fail_and_boots_on_warn() {
        assert!(
            readiness_ok(&[Check::pass("a", "ok"), Check::warn("b", "meh", "fix")]),
            "only Pass/Warn ⇒ the seller may boot"
        );
        assert!(
            !readiness_ok(&[Check::pass("a", "ok"), Check::fail("b", "bad", "fix")]),
            "any Fail ⇒ the seller must be refused"
        );
    }

    // #473: the perms leg VERIFIES the owner-only invariant bootstrap enforces — PASS when owner-only,
    // WARN for a seat only its named buyers can reach, FAIL for one strangers can reach by EITHER open
    // surface (the bool is `serves_strangers`, not `claim_open_pool`). Pure over two real dirs,
    // so no agent or network. Access-exposure is orthogonal to the mint (testnut vs real is irrelevant).
    #[cfg(all(unix, feature = "wallet"))]
    #[test]
    fn home_permissions_warns_targeted_and_fails_open_pool_on_a_loose_home() {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir().join(format!("mp-perms-{}", std::process::id()));
        let home = base.join("home");
        let wallet = home.join("wallet");
        std::fs::create_dir_all(&wallet).expect("mk dirs");

        // Owner-only ⇒ PASS, whatever the seat type.
        std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(&wallet, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(
            checks::check_home_permissions(home.clone(), wallet.clone(), false).status,
            Status::Pass,
            "owner-only home and wallet must pass"
        );

        // Loosen the home to world-readable: targeted ⇒ WARN, open-pool ⇒ FAIL.
        std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            checks::check_home_permissions(home.clone(), wallet.clone(), false).status,
            Status::Warn,
            "a group/world-accessible home is a WARN for a seat only its named buyers can reach"
        );
        assert_eq!(
            checks::check_home_permissions(home.clone(), wallet.clone(), true).status,
            Status::Fail,
            "…and a FAIL for a seat strangers can reach — by EITHER open surface, not open-pool alone"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    // ---- Issue #715: doctor inspects the configured harness's credential directory ----

    #[cfg(feature = "wallet")]
    fn seller_for_agents(agents: Vec<String>, agent_command: Vec<String>) -> maxplayer_core::home::SellerConfig {
        maxplayer_core::home::SellerConfig {
            agent_command,
            rate_sats: 5,
            takes_no_payment: false,
            git_remote: "https://example.invalid/repo".into(),
            job_timeout_secs: None,
            agents,
            claim_open_pool: false,
            accept_open_targeted: false,
            accept_offers_only_from: Vec::new(),
            offer_backfill_secs: 0,
            contribution_enabled: true,
            slots: 1,
            claim_award_timeout_secs: None,
            min_claim_remaining_secs: None,
        }
    }

    #[cfg(feature = "wallet")]
    fn claude_preset_table() -> std::collections::BTreeMap<String, maxplayer_core::home::AgentPresetConfig> {
        let existing = std::env::current_exe()
            .expect("current exe")
            .to_string_lossy()
            .into_owned();
        let mut presets = std::collections::BTreeMap::new();
        presets.insert(
            "claude".to_owned(),
            maxplayer_core::home::AgentPresetConfig::acp(vec![existing]),
        );
        presets
    }

    /// RED-PROVE: a harness whose credential directory is missing EVERYWHERE must still be a
    /// finding. Cursor is the harness with more than one known location, and a missing candidate
    /// there cannot be a finding on its own — only the operator's actual build decides which of the
    /// two exists, so warning on the absent one would fire on every correct cursor seat.
    ///
    /// The bound belongs to the HARNESS, not to each candidate. Make "missing is fine" a property of
    /// the individual path and a cursor seat with NO credential directory at all passes silently,
    /// which is the exact defect this check was widened to fix, inverted: before, it inspected the
    /// wrong directory and passed; after, it would inspect nothing and pass. A check that passes
    /// having looked at nothing is the worse of the two.
    #[cfg(feature = "wallet")]
    #[test]
    fn a_cursor_seat_with_no_credential_directory_anywhere_is_a_finding() {
        // A home that is deliberately never created, so BOTH cursor candidates are absent. Built from
        // the pid rather than a fixed name: a fixed path under the shared temp directory is another
        // user's to create, and this test's whole meaning is that the path does not exist.
        let home = std::env::temp_dir()
            .join(format!("maxplayer-doctor-unlinked-cursor-{}", std::process::id()));
        assert!(!home.exists(), "the fixture home must not exist: {}", home.display());
        let existing = std::env::current_exe()
            .expect("current exe")
            .to_string_lossy()
            .into_owned();
        let mut presets = std::collections::BTreeMap::new();
        presets.insert(
            "cursor".to_owned(),
            maxplayer_core::home::AgentPresetConfig::acp(vec![existing]),
        );
        let seller = seller_for_agents(vec!["cursor".into()], vec!["ignored".into()]);
        let check = checks::check_harness_credential_permissions(
            Some(seller),
            presets,
            Some(home),
            maxplayer_core::agent_presets::AdapterHost::Host,
        );
        assert_ne!(
            check.status,
            Status::Pass,
            "a cursor seat with no credential directory anywhere must not pass silently: {}",
            check.render()
        );
        let rendered = check.render();
        assert!(
            rendered.contains("cursor"),
            "the finding must name the harness it could not find a directory for: {rendered}"
        );
    }

    /// RED-PROVE on the PR base: the direction this change was MADE for. `<home>/.config/cursor`
    /// exists and `<home>/.cursor` does not — a seat whose Cursor build wrote the measured location.
    ///
    /// On the base this check resolved ONE cursor directory (`<home>/.cursor`) and stat-ed it with
    /// absence treated as an error, so this seat took a WARN naming a path it had correctly never
    /// created. The sibling test above only covers both-absent, which WARNS on the base and on this
    /// head alike — it would pass without the grouping. This one is the case the grouping exists for:
    /// the check must Pass and must name the directory it really inspected.
    #[cfg(feature = "wallet")]
    #[test]
    fn a_cursor_seat_that_linked_at_the_measured_location_passes_and_names_it() {
        // Built from the pid, not a fixed name: a fixed path under the shared temp directory is
        // another user's to create, and this test writes into it.
        let home = std::env::temp_dir()
            .join(format!("maxplayer-doctor-configcursor-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let measured = home.join(".config").join("cursor");
        std::fs::create_dir_all(&measured).expect("create the measured cursor credential directory");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&measured, std::fs::Permissions::from_mode(0o700))
                .expect("tighten the fixture directory");
        }
        let documented = home.join(".cursor");
        assert!(
            !documented.exists(),
            "the documented location must stay absent: {}",
            documented.display()
        );
        let existing = std::env::current_exe()
            .expect("current exe")
            .to_string_lossy()
            .into_owned();
        let mut presets = std::collections::BTreeMap::new();
        presets.insert(
            "cursor".to_owned(),
            maxplayer_core::home::AgentPresetConfig::acp(vec![existing]),
        );
        let seller = seller_for_agents(vec!["cursor".into()], vec!["ignored".into()]);
        let check = checks::check_harness_credential_permissions(
            Some(seller),
            presets,
            Some(home.clone()),
            maxplayer_core::agent_presets::AdapterHost::Host,
        );
        let rendered = check.render();
        let _ = std::fs::remove_dir_all(&home);
        assert_eq!(
            check.status,
            Status::Pass,
            "a cursor seat linked at the measured location must pass: {rendered}"
        );
        assert!(
            rendered.contains(&measured.display().to_string()),
            "the pass line must name the directory it actually inspected: {rendered}"
        );
        assert!(
            !rendered.contains("not linked to an account"),
            "a linked seat must not be reported as unlinked: {rendered}"
        );
    }

    /// RED-PROVE: a raw `--agent-argv` hatch must SAY it cannot resolve, and must not name a
    /// guessed path. Fall back to `~/.claude` (or sniff argv) and this goes red — the detail
    /// would contain `.claude` and the status might even Pass.
    #[cfg(feature = "wallet")]
    #[test]
    fn harness_credential_check_unresolvable_hatch_says_so_and_does_not_guess() {
        let existing = std::env::current_exe()
            .expect("current exe")
            .to_string_lossy()
            .into_owned();
        let seller = seller_for_agents(Vec::new(), vec![existing, "claude-agent-acp".into()]);
        let check = checks::check_harness_credential_permissions(
            Some(seller),
            std::collections::BTreeMap::new(),
            Some(std::path::PathBuf::from("/home/seat")),
            maxplayer_core::agent_presets::AdapterHost::Host,
        );
        // SKIP, not WARN (#1015): nothing was measured and nothing is wrong. The property this test
        // defends is unchanged and is asserted below — the line must SAY it could not resolve and
        // must name no guessed path. What must never happen is `Pass`, which would claim an
        // inspection that did not occur.
        assert_eq!(
            check.status,
            Status::Skip,
            "an unresolvable hatch measured nothing, so it is a SKIP — never a silent pass: {}",
            check.render()
        );
        assert_ne!(
            check.status,
            Status::Pass,
            "an unresolvable hatch must never read as a clean credential check: {}",
            check.render()
        );
        let rendered = check.render();
        assert!(
            rendered.contains("cannot resolve") || rendered.contains("will not guess"),
            "must say it cannot resolve: {rendered}"
        );
        assert!(
            !rendered.contains(".claude"),
            "must not guess a default harness directory: {rendered}"
        );
        assert_ne!(
            check.status,
            Status::Fail,
            "unresolvable is advisory, not a boot-blocker: {rendered}"
        );
    }

    /// An unknown / custom label is the same case as the hatch: say so, never fall back.
    #[cfg(feature = "wallet")]
    #[test]
    fn harness_credential_check_unknown_label_does_not_fall_back_to_a_builtin() {
        let existing = std::env::current_exe()
            .expect("current exe")
            .to_string_lossy()
            .into_owned();
        let mut presets = std::collections::BTreeMap::new();
        presets.insert(
            "grok".to_owned(),
            maxplayer_core::home::AgentPresetConfig::acp(vec![existing]),
        );
        let seller = seller_for_agents(vec!["grok".into()], vec!["ignored".into()]);
        let check = checks::check_harness_credential_permissions(
            Some(seller),
            presets,
            Some(std::path::PathBuf::from("/home/seat")),
            maxplayer_core::agent_presets::AdapterHost::Host,
        );
        // SKIP since #1015 — an unknown label has no known credential path, so nothing was measured.
        assert_eq!(check.status, Status::Skip, "{}", check.render());
        let rendered = check.render();
        assert!(rendered.contains("grok"), "must name the unresolvable harness: {rendered}");
        assert!(
            !rendered.contains(".claude") && !rendered.contains(".cursor") && !rendered.contains(".codex"),
            "must not fall back to a built-in directory: {rendered}"
        );
    }

    /// No [seller] / no HOME / registry refusal: each is a NAMED cannot-resolve `Skip` — never a
    /// guessed path, and never a silent skip either. "Silent" is the word that matters: since #1015
    /// these are `Status::Skip` rather than `Status::Warn`, and the test holds the line that made
    /// them WARNs in the first place by asserting each one still says WHAT it could not resolve and
    /// still refuses to read as a pass. A skip that printed nothing, or that rendered `PASS`, is the
    /// regression this guards.
    #[cfg(feature = "wallet")]
    #[test]
    fn harness_credential_check_carries_absence_rather_than_inventing_a_path() {
        let none = checks::check_harness_credential_permissions(
            None,
            std::collections::BTreeMap::new(),
            Some(std::path::PathBuf::from("/home/seat")),
            maxplayer_core::agent_presets::AdapterHost::Host,
        );
        assert_eq!(none.status, Status::Skip, "{}", none.render());
        assert!(none.detail.contains("no [seller] section"), "{}", none.render());
        assert!(
            none.render().starts_with("SKIP"),
            "an absent cause must be visible in the report, not swallowed: {}",
            none.render()
        );

        let seller = seller_for_agents(vec!["claude".into()], vec!["ignored".into()]);
        let no_home = checks::check_harness_credential_permissions(
            Some(seller.clone()),
            claude_preset_table(),
            None,
            maxplayer_core::agent_presets::AdapterHost::Host,
        );
        assert_eq!(no_home.status, Status::Skip, "{}", no_home.render());
        assert!(
            no_home.detail.contains("HOME") && no_home.detail.contains("cannot resolve"),
            "{}",
            no_home.render()
        );

        let refused = checks::check_harness_credential_permissions(
            Some(seller_for_agents(
                vec!["ghostxyz-not-a-preset".into()],
                vec!["ignored".into()],
            )),
            std::collections::BTreeMap::new(),
            Some(std::path::PathBuf::from("/home/seat")),
            maxplayer_core::agent_presets::AdapterHost::Host,
        );
        assert_eq!(refused.status, Status::Skip, "{}", refused.render());
        assert!(
            refused.detail.contains("cannot inspect") || refused.detail.contains("did not resolve"),
            "{}",
            refused.render()
        );
        for check in [&none, &no_home, &refused] {
            assert_ne!(
                check.status,
                Status::Pass,
                "a check that inspected nothing must never render as a clean result: {}",
                check.render()
            );
        }
    }

    // The mask is 0o022 (group/other WRITE), not 0o077 (any group/other access). A 0755 directory
    // is the typical umask leftover that is NOT the issue's finding; a 0775 directory and a 0664
    // settings.json are. RED-PROVE: switching the mask to 0o077 reds the 0755 Pass.
    #[cfg(all(unix, feature = "wallet"))]
    #[test]
    fn harness_credential_check_flags_group_write_not_group_read() {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir().join(format!(
            "mp-harness-creds-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let claude_dir = base.join(".claude");
        std::fs::create_dir_all(&claude_dir).expect("mk .claude");
        let seller = seller_for_agents(vec!["claude".into()], vec!["ignored".into()]);
        let presets = claude_preset_table();
        let run = |user_home: &std::path::PathBuf| {
            checks::check_harness_credential_permissions(
                Some(seller.clone()),
                presets.clone(),
                Some(user_home.clone()),
                maxplayer_core::agent_presets::AdapterHost::Host,
            )
        };

        // Owner-only directory, no settings.json ⇒ Pass.
        std::fs::set_permissions(&claude_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let tight = run(&base);
        assert_eq!(tight.status, Status::Pass, "owner-only dir must pass: {}", tight.render());
        assert!(tight.detail.contains(&claude_dir.display().to_string()), "{}", tight.render());

        // 0755 = group/other read+execute, not write. 0o077 would flag this; 0o022 must not.
        std::fs::set_permissions(&claude_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let readable = run(&base);
        assert_eq!(
            readable.status,
            Status::Pass,
            "group-readable (0755) is not the write-injection finding: {}",
            readable.render()
        );

        // 0775 = group-writable directory — the issue's measured dir mode.
        std::fs::set_permissions(&claude_dir, std::fs::Permissions::from_mode(0o775)).unwrap();
        let writable = run(&base);
        assert_eq!(
            writable.status,
            Status::Warn,
            "a group-writable credential dir must WARN: {}",
            writable.render()
        );
        assert_ne!(writable.status, Status::Fail, "advisory, not an alarm: {}", writable.render());
        assert!(
            writable.detail.contains("inert") && writable.detail.contains("second account"),
            "copy must carry the single-account bound: {}",
            writable.render()
        );
        assert!(
            !writable.detail.to_lowercase().contains("compromis"),
            "must not imply the operator is currently compromised: {}",
            writable.render()
        );

        // Directory tight again; settings.json group-writable — the sharper half (steers the harness).
        std::fs::set_permissions(&claude_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let settings = claude_dir.join("settings.json");
        std::fs::write(&settings, "{}\n").unwrap();
        std::fs::set_permissions(&settings, std::fs::Permissions::from_mode(0o664)).unwrap();
        let steered = run(&base);
        assert_eq!(
            steered.status,
            Status::Warn,
            "group-writable settings.json must WARN: {}",
            steered.render()
        );
        assert!(
            steered.detail.contains("settings.json"),
            "must name the steering file: {}",
            steered.render()
        );

        // 0644 settings.json is group-readable, not writable — not the injection surface.
        std::fs::set_permissions(&settings, std::fs::Permissions::from_mode(0o644)).unwrap();
        let readable_settings = run(&base);
        assert_eq!(
            readable_settings.status,
            Status::Pass,
            "group-readable settings.json is not the write finding: {}",
            readable_settings.render()
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// A credential directory that is not there is a WARN, never a silent skip — same tooth as the
    /// home-perms check. RED-PROVE: `continue` on a missing dir and a 0755-passing mask would Pass this.
    ///
    /// ⚠ NAMED FOR WHAT IT EXERCISES: ABSENCE. It was called `..._metadata_error_...` and never drove a
    /// metadata error — it creates a home with no `.claude` in it, which is `NotFound`. The other arm of
    /// that match, a stat that fails for a reason other than absence (a parent that denies it), has NO
    /// test. Left uncovered and named here rather than papered over with one that would have to fake a
    /// stat failure to run.
    ///
    /// The FINDING here is now "this harness is not linked to an account" rather than "could not read
    /// the path". Absence stopped being a stat failure when a harness gained more than one candidate
    /// directory: for cursor, one of the two is expected to be missing on any given build, so absence
    /// is judged per HARNESS and only reported when every candidate is gone. A genuine metadata error
    /// (a parent that denies the stat, say) is still reported as `could not read`, which is the other
    /// arm of the same match. The tooth this test guards is unchanged: missing must never Pass.
    #[cfg(all(unix, feature = "wallet"))]
    #[test]
    fn harness_credential_check_absent_directory_is_warn_not_silent_skip() {
        let base = std::env::temp_dir().join(format!(
            "mp-harness-creds-missing-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&base).expect("mk user home");
        // No `.claude` directory — metadata of the credential dir fails.
        let seller = seller_for_agents(vec!["claude".into()], vec!["ignored".into()]);
        let check = checks::check_harness_credential_permissions(
            Some(seller),
            claude_preset_table(),
            Some(base.clone()),
            maxplayer_core::agent_presets::AdapterHost::Host,
        );
        // Still a WARN after #1015, and deliberately so: this is a real finding about a real,
        // RESOLVED path — the harness is not linked to an account, so the pre-advertise probe will
        // fail and the seat will not advertise. #1015 moved the not-applicable outcomes to
        // `Status::Skip`; sweeping this one along would hide a finding behind the new label.
        assert_eq!(
            check.status,
            Status::Warn,
            "a missing credential dir must WARN, not skip: {}",
            check.render()
        );
        assert!(
            check.detail.contains("not linked to an account") && check.detail.contains(".claude"),
            "must name the harness and the path it looked for: {}",
            check.render()
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// #1015, THE DEFECT ITSELF: one doctor run must not PASS the agent preset check and WARN the
    /// credential check about a registry that "did not resolve", with a remedy naming the check that
    /// just passed.
    ///
    /// The seat modelled here is the one from the field report: `[sandbox] mode = "docker"` (hence
    /// `AdapterHost::Container`) and a BUILT-IN preset with no `[agents]` override, so resolution
    /// runs the real built-in resolver rather than short-circuiting on a custom argv. Under
    /// `Container` that resolver keeps argv0 bare for the image's PATH and never consults the host,
    /// so the preset check PASSes on any machine — including CI, where `claude-agent-acp` is absent.
    ///
    /// RED-PROVE on the base: the credential check hardcoded `AdapterHost::Host`, so on a host
    /// without the adapter it took the Err arm and returned exactly the reported WARN + circular
    /// remedy — `assert_eq!(Status::Skip)` and the two `!contains` assertions all go red. On a host
    /// that DOES have the adapter on PATH the base instead inspected host `$HOME` and WARNed
    /// "not linked to an account" for a temp home with no `.claude`, so the status assertion goes
    /// red there too. The test cannot pass on the base either way.
    #[cfg(feature = "wallet")]
    #[test]
    fn docker_seat_does_not_get_a_pass_and_a_did_not_resolve_warn_in_one_run() {
        let base = std::env::temp_dir().join(format!(
            "mp-harness-creds-1015-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&base).expect("mk user home");
        let seller = seller_for_agents(vec!["claude".into()], vec!["ignored".into()]);
        // No `[agents]` override: the built-in resolver runs, which is what makes Host and Container
        // diverge at all. A custom preset returns its argv for either host and would not exercise it.
        let presets = std::collections::BTreeMap::new();
        let container = maxplayer_core::agent_presets::AdapterHost::Container;

        let preset = checks::check_agent_registry(Some(seller.clone()), presets.clone(), container);
        let creds = checks::check_harness_credential_permissions(
            Some(seller),
            presets,
            Some(base.clone()),
            container,
        );
        let _ = std::fs::remove_dir_all(&base);

        assert_eq!(
            preset.status,
            Status::Pass,
            "a docker seat resolves its adapter in the image, so the preset check passes: {}",
            preset.render()
        );
        assert_eq!(
            creds.status,
            Status::Skip,
            "the credential check has no host surface to measure on a docker seat, so it skips — \
             it must neither WARN about a registry that resolved nor PASS on a path the container \
             cannot read: {}",
            creds.render()
        );
        let rendered = creds.render();
        assert!(
            !rendered.contains("fix the agent preset check first"),
            "the remedy must never point at a check that passed (#1015): {rendered}"
        );
        assert!(
            !rendered.contains("did not resolve"),
            "the registry DID resolve for this seat — the line must not claim otherwise: {rendered}"
        );
        assert!(
            rendered.contains("docker"),
            "the skip must name the reason it is not applicable: {rendered}"
        );
    }

    /// The two checks must be the SAME resolve on the SAME inputs, for every host — the invariant
    /// whose breach was #1015. Asserted as a property over both `AdapterHost` values rather than as
    /// one scenario: whenever the preset check reports a resolved registry, the credential check must
    /// not report an unresolved one, and vice versa.
    ///
    /// RED-PROVE on the base: the `Container` iteration reproduces the contradiction directly on any
    /// machine without `claude-agent-acp` on PATH.
    #[cfg(feature = "wallet")]
    #[test]
    fn both_checks_agree_about_whether_the_registry_resolved() {
        let base = std::env::temp_dir().join(format!(
            "mp-harness-creds-agree-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&base).expect("mk user home");
        let seller = seller_for_agents(vec!["claude".into()], vec!["ignored".into()]);
        for host in [
            maxplayer_core::agent_presets::AdapterHost::Host,
            maxplayer_core::agent_presets::AdapterHost::Container,
        ] {
            let presets = std::collections::BTreeMap::new();
            let preset =
                checks::check_agent_registry(Some(seller.clone()), presets.clone(), host);
            let creds = checks::check_harness_credential_permissions(
                Some(seller.clone()),
                presets,
                Some(base.clone()),
                host,
            );
            let preset_resolved = preset.status != Status::Fail;
            let creds_says_unresolved = creds.detail.contains("did not resolve");
            assert!(
                !(preset_resolved && creds_says_unresolved),
                "{host:?}: the preset check resolved the registry while the credential check claimed \
                 it did not — the two must pass identical inputs to seller_agents::resolve (#1015)\n  \
                 {}\n  {}",
                preset.render(),
                creds.render()
            );
            assert!(
                !creds.render().contains("fix the agent preset check first"),
                "{host:?}: circular remedy: {}",
                creds.render()
            );
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A docker seat must not be measured against host credential directories AT ALL — not even to
    /// collect a finding. The same 0777 `~/.claude` that is a real WARN for a host-executor seat is
    /// irrelevant to a docker seat, whose container cannot read it.
    ///
    /// This is the pair that proves the divergence is deliberate rather than a silenced check: one
    /// directory, two hosts, two different and individually correct verdicts. RED-PROVE in BOTH
    /// directions — make the docker arm inspect host paths and the `Skip`/`!contains` assertions go
    /// red; silence the check for everyone and the `Host` WARN goes red.
    #[cfg(all(unix, feature = "wallet"))]
    #[test]
    fn a_docker_seat_does_not_inspect_host_credential_directories_but_a_host_seat_still_does() {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir().join(format!(
            "mp-harness-creds-1015-docker-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let claude_dir = base.join(".claude");
        std::fs::create_dir_all(&claude_dir).expect("mk .claude");
        std::fs::set_permissions(&claude_dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        let seller = seller_for_agents(vec!["claude".into()], vec!["ignored".into()]);
        // A custom preset, so BOTH hosts resolve and the only variable left is where the adapter
        // runs — isolating the inspection decision from the resolution one.
        let presets = claude_preset_table();

        let host_seat = checks::check_harness_credential_permissions(
            Some(seller.clone()),
            presets.clone(),
            Some(base.clone()),
            maxplayer_core::agent_presets::AdapterHost::Host,
        );
        let docker_seat = checks::check_harness_credential_permissions(
            Some(seller),
            presets,
            Some(base.clone()),
            maxplayer_core::agent_presets::AdapterHost::Container,
        );
        let _ = std::fs::remove_dir_all(&base);

        assert_eq!(
            host_seat.status,
            Status::Warn,
            "a host-executor seat reads this very directory, so a world-writable one is a real \
             finding and must still WARN: {}",
            host_seat.render()
        );
        assert!(
            host_seat.detail.contains(&claude_dir.display().to_string()),
            "the finding must name the path: {}",
            host_seat.render()
        );
        assert_eq!(
            docker_seat.status,
            Status::Skip,
            "a docker seat's jobs cannot read this directory, so its permissions are not a finding \
             about that seat: {}",
            docker_seat.render()
        );
        assert!(
            !docker_seat.detail.contains(&claude_dir.display().to_string()),
            "the skip must not name a path it did not inspect: {}",
            docker_seat.render()
        );
        assert!(
            !docker_seat.render().contains("(fix:"),
            "a skip has nothing to repair, so it carries a `why:` note and never a `fix:` remedy: {}",
            docker_seat.render()
        );
    }

    /// `Status::Skip` is a REPORTING distinction, never a severity one: it must be visibly distinct
    /// from PASS in the output, and must not change the exit code or the boot gate.
    ///
    /// RED-PROVE: make `skip` an alias for `pass` and the label/`why:` assertions go red; make it
    /// blocking and the `exit_code`/`readiness_ok` assertions go red.
    #[test]
    fn a_skip_is_reported_distinctly_and_blocks_nothing() {
        let skipped = Check::skip("example", "nothing to inspect", "not applicable here");
        let rendered = skipped.render();
        assert!(rendered.starts_with("SKIP"), "{rendered}");
        assert!(
            rendered.contains("(why: not applicable here)"),
            "a skip explains itself; it does not prescribe a repair: {rendered}"
        );
        assert!(
            !rendered.contains("(fix:"),
            "a skip must never be phrased as a remedy — that is how #1015 read: {rendered}"
        );
        assert_ne!(skipped.status, Status::Pass, "a skip is not a pass");
        assert_ne!(skipped.status, Status::Warn, "a skip is not a finding");

        let results = vec![Check::pass("ok", "fine"), skipped];
        assert_eq!(exit_code(&results), SUCCESS, "a skip must not fail the exit");
        assert!(readiness_ok(&results), "a skip must not block boot");
    }

    // RED-PROVE (wiring): drop the `check_harness_credential_permissions` push from `build_checks`
    // and this goes red — no boot-gate result names the unlabelled hatch as unresolvable.
    //
    // The expected status is `Skip` since #1015: an unlabelled hatch has no known credential path, so
    // the check measures nothing. The wiring property under test is unchanged — the gate must still
    // RUN this check and still SAY what it could not resolve.
    #[cfg(feature = "wallet")]
    #[test]
    fn harness_credential_check_is_wired_into_the_boot_gate() {
        let tmp = std::env::temp_dir().join(format!(
            "maxplayer-doctor-harness-creds-715-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut home = resolve_doctor_home(Some(tmp.clone())).expect("bootstrap the home");
        let existing = std::env::current_exe()
            .expect("current exe")
            .to_string_lossy()
            .into_owned();
        home.config.seller = Some(seller_for_agents(Vec::new(), vec![existing]));
        home.config.relay_url = "not-a-relay-url".into();
        home.config.accepted_mints = Vec::new();

        let results = run_checks(build_checks(&home, false));
        assert!(
            results.iter().any(|c| {
                c.name == "harness credential permissions"
                    && c.status == Status::Skip
                    && (c.detail.contains("cannot resolve") || c.detail.contains("will not guess") || c.detail.contains("no preset label"))
            }),
            "build_checks must run the harness credential check and SKIP, saying so, on an unlabelled hatch; got: {:?}",
            results.iter().map(Check::render).collect::<Vec<_>>()
        );

        std::fs::remove_dir_all(&tmp).ok();
    }

    // ---- Issue #553: bounded transient-retry over the startup readiness gate ----
    //
    // These drive `run_readiness_with_retry` directly with SCRIPTED check-sets and an injected
    // recording `sleep` (the waits are captured, never actually slept), so the schedule and ceiling
    // are exercised in microseconds. They are plain `#[test]`s — the retry driver is feature-neutral
    // logic — so they run in BOTH the default-feature and the `acp` CI jobs (non-inert in each).

    /// Outcome of one scripted gate drive: the verdict, how many times the checks were re-run, the
    /// waits the gate asked to sleep (recorded, NOT slept — the real `readiness_backoff` is used, so
    /// this vector also pins the schedule), and the captured stdout/stderr.
    struct GateDrive {
        result: Result<(), ()>,
        attempts: usize,
        waits: Vec<std::time::Duration>,
        out: String,
        err: String,
    }

    fn drive_gate(
        max_attempts: u32,
        mut script: impl FnMut(usize) -> Vec<Check>,
    ) -> GateDrive {
        let attempts = std::cell::Cell::new(0usize);
        let waits = std::cell::RefCell::new(Vec::new());
        let mut out: Vec<u8> = Vec::new();
        let mut err: Vec<u8> = Vec::new();
        let result = run_readiness_with_retry(
            || {
                let n = attempts.get();
                attempts.set(n + 1);
                script(n)
            },
            max_attempts,
            readiness_backoff,
            |wait| waits.borrow_mut().push(wait),
            &mut out,
            &mut err,
        );
        GateDrive {
            result,
            attempts: attempts.get(),
            waits: waits.into_inner(),
            out: String::from_utf8(out).unwrap(),
            err: String::from_utf8(err).unwrap(),
        }
    }

    // The retry PREDICATE: worthwhile only when there IS a blocking Fail and EVERY blocking Fail is
    // transient. This is the classification the whole fix keys on (fault CLASS, not outcome severity).
    #[test]
    fn transient_retry_worthwhile_requires_all_blocking_fails_transient() {
        assert!(
            !transient_retry_worthwhile(&[Check::pass("a", "ok"), Check::warn("b", "meh", "x")]),
            "no blocking Fail ⇒ nothing to retry"
        );
        assert!(
            transient_retry_worthwhile(&[Check::fail_transient("relay reachability", "down", "x")]),
            "a lone transient Fail is retry-worthwhile"
        );
        assert!(
            !transient_retry_worthwhile(&[Check::fail("seller key", "missing", "x")]),
            "a lone unrecoverable Fail is not"
        );
        assert!(
            !transient_retry_worthwhile(&[
                Check::fail_transient("relay reachability", "down", "x"),
                Check::fail("seller key", "missing", "x"),
            ]),
            "one unrecoverable among transients ⇒ refuse, not retry"
        );
        assert!(
            transient_retry_worthwhile(&[
                Check::warn("mint reachability", "degraded", "x"),
                Check::fail_transient("relay reachability", "down", "x"),
            ]),
            "a non-blocking WARN does not defeat retry"
        );
    }

    // (1) A transient blip that clears on re-run BOOTS the seller — the recovery #553 asks for.
    // RED-PROVE: delete the retry branch in `run_readiness_with_retry` (refuse on the first Fail) and
    // this goes red — attempt 1's transient Fail is treated as fatal and the box never re-runs.
    #[test]
    fn transient_failure_then_success_boots() {
        let run = drive_gate(READINESS_MAX_ATTEMPTS, |n| {
            if n == 0 {
                vec![Check::fail_transient("relay reachability", "relay down", "check relay")]
            } else {
                vec![Check::pass("relay reachability", "connected + NIP-42 authenticated")]
            }
        });
        assert_eq!(run.result, Ok(()), "a transient blip that clears must boot; stderr: {}", run.err);
        assert_eq!(run.attempts, 2, "exactly one retry after the blip");
        assert_eq!(
            run.waits,
            vec![readiness_backoff(1)],
            "exactly one backoff — the first-retry wait"
        );
        assert!(run.out.contains("retry 1/"), "operator must see the retry wait: {}", run.out);
        assert!(run.out.contains("starting seller"), "the recovered gate boots: {}", run.out);
    }

    // (2) An unrecoverable misconfiguration refuses on the FIRST pass — no retry, no sleep — because
    // re-running cannot conjure a missing key. RED-PROVE: make `transient_retry_worthwhile` ignore the
    // `transient` marker (retry on any Fail) and this goes red — `attempts` climbs past 1 and the gate
    // sleeps before the inevitable refusal.
    #[test]
    fn unrecoverable_failure_refuses_immediately_without_retry() {
        let run = drive_gate(READINESS_MAX_ATTEMPTS, |_| {
            vec![Check::fail("seller key", "key missing — seller has no signing key", "generate the key")]
        });
        assert_eq!(run.result, Err(()), "an unrecoverable failure must refuse");
        assert_eq!(run.attempts, 1, "no retry on an unrecoverable failure");
        assert!(run.waits.is_empty(), "must not sleep before refusing an unrecoverable failure");
        assert!(
            run.err.contains("REFUSING to start"),
            "the fail-closed refusal message is preserved: {}",
            run.err
        );
    }

    // (3) A transient failure that NEVER clears exhausts the bounded retries, then refuses — the
    // fail-closed CEILING. Pins the exact schedule (20s,40s,60s,80s = 200s) and that the box is
    // ultimately refused, not looping forever. RED-PROVE: dropping the `attempt < max_attempts` guard
    // (unbounded loop) hangs this test instead of returning Err.
    #[test]
    fn exhausted_transient_retries_still_refuse_fail_closed() {
        use std::time::Duration;
        let run = drive_gate(READINESS_MAX_ATTEMPTS, |_| {
            vec![Check::fail_transient("relay reachability", "relay down", "check relay")]
        });
        assert_eq!(run.result, Err(()), "exhausted transient retries must still refuse");
        assert_eq!(
            run.attempts,
            READINESS_MAX_ATTEMPTS as usize,
            "every attempt is consumed before refusing"
        );
        assert_eq!(
            run.waits,
            vec![
                readiness_backoff(1),
                readiness_backoff(2),
                readiness_backoff(3),
                readiness_backoff(4),
            ],
            "linear backoff across the four inter-attempt waits"
        );
        assert_eq!(
            run.waits.iter().sum::<Duration>(),
            Duration::from_secs(200),
            "documented 200s worst-case added wait over 5 attempts"
        );
        assert!(
            run.err.contains("REFUSING to start"),
            "the fail-closed refusal message is preserved: {}",
            run.err
        );
    }

    // (4) A mixed set — a transient Fail ALONGSIDE an unrecoverable one — refuses immediately: ANY
    // unrecoverable blocking failure defeats retry, so a genuinely misconfigured seat never burns the
    // backoff budget on a dependency that would not have saved it.
    #[test]
    fn any_unrecoverable_failure_defeats_transient_retry() {
        let run = drive_gate(READINESS_MAX_ATTEMPTS, |_| {
            vec![
                Check::fail_transient("relay reachability", "relay down", "check relay"),
                Check::fail("seller key", "key missing", "generate the key"),
            ]
        });
        assert_eq!(run.result, Err(()));
        assert_eq!(run.attempts, 1, "a single unrecoverable failure refuses at once");
        assert!(run.waits.is_empty(), "no sleep when an unrecoverable failure is present");
    }

    // ---- nix is optional: an advisory row that never blocks a seller boot (reverses #745's gate) ----

    #[cfg(feature = "wallet")]
    #[test]
    fn nix_check_passes_when_nix_runs_from_path() {
        let check = checks::fold_nix(true, None);
        assert_eq!(check.status, Status::Pass, "{}", check.render());
    }

    // Not installed anywhere ⇒ WARN (never FAIL), saying nix is optional and what it is for, and
    // the ONE message carries BOTH remedies: the Determinate one-liner AND the PATH-skew case by
    // name (a systemd unit does not source a login shell, so an installed nix can be absent from
    // the service PATH) with the systemd fix — the probe cannot always tell the two apart, so the
    // operator must be able to.
    #[cfg(feature = "wallet")]
    #[test]
    fn nix_check_without_nix_warns_with_installer_one_liner_and_names_path_skew() {
        let check = checks::fold_nix(false, None);
        assert_eq!(
            check.status,
            Status::Warn,
            "a missing nix must not block boot: {}",
            check.render()
        );
        assert_eq!(
            exit_code(&[check.clone()]),
            SUCCESS,
            "a missing nix must not fail doctor"
        );
        let rendered = check.render();
        assert!(
            rendered.contains("optional"),
            "must say nix is optional: {rendered}"
        );
        assert!(
            rendered.contains("where jobs run") && rendered.contains("no [sandbox]"),
            "must say where nix would be used: {rendered}"
        );
        assert!(
            !rendered.contains("must not serve") && !rendered.contains("can never do"),
            "the old requirement wording must be gone: {rendered}"
        );
        assert!(
            rendered
                .contains("curl -fsSL https://install.determinate.systems/nix | sh -s -- install"),
            "must carry the Determinate one-liner: {rendered}"
        );
        assert!(
            rendered.contains("login shell") && rendered.contains("systemd"),
            "must name the PATH-skew case: {rendered}"
        );
        assert!(
            rendered.contains("systemctl edit"),
            "must carry the systemd fix, not just name the skew: {rendered}"
        );
    }

    // The skew DETECTED: nix runs from a well-known install location but is off this process's
    // PATH. The gate must not misread the installed box as an uninstalled one — the message says
    // installed, names where, gives the systemd fix, and does not tell the operator to reinstall.
    #[cfg(feature = "wallet")]
    #[test]
    fn nix_check_reports_an_installed_off_path_nix_as_path_skew_not_uninstalled() {
        let check = checks::fold_nix(
            false,
            Some(std::path::PathBuf::from("/nix/var/nix/profiles/default/bin/nix")),
        );
        assert_eq!(check.status, Status::Warn, "{}", check.render());
        let rendered = check.render();
        assert!(
            rendered.contains("IS installed")
                && rendered.contains("/nix/var/nix/profiles/default/bin"),
            "must say nix is installed and name where: {rendered}"
        );
        assert!(
            rendered.contains("login shell") && rendered.contains("systemctl edit"),
            "must name the skew and carry the systemd fix: {rendered}"
        );
        // One message still carries BOTH remedies, but the reinstall is explicitly marked as the
        // wrong move for THIS box — never a bare "install nix" over an installed one.
        assert!(
            rendered.contains("do NOT reinstall"),
            "must not read as telling an installed box to reinstall: {rendered}"
        );
        assert!(
            rendered
                .contains("curl -fsSL https://install.determinate.systems/nix | sh -s -- install"),
            "the one message carries both remedies: {rendered}"
        );
        assert!(rendered.contains("optional"), "{rendered}");
    }

    // The key behaviour: a seller seat with NO working nix boots. Drives the gate's real registry
    // (`build_checks_with_nix_probe`, what `build_checks` runs with the production probe) with a
    // missing-nix verdict on any box, including one where nix works, for both miss variants: the
    // nix row is WARN, never FAIL. Then the gate itself (`run_readiness_with_retry`) is driven over
    // the seat's nix row and must start the seller. A hook-only seat keeps its SKIP row.
    // Red-proof: make `fold_nix`'s miss a FAIL again and every assertion below on a seller seat
    // fails (the gate refuses).
    #[cfg(feature = "wallet")]
    #[test]
    fn seller_boot_gate_does_not_refuse_a_nix_less_seat() {
        let tmp = std::env::temp_dir().join(format!(
            "maxplayer-doctor-nix-optional-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut home = resolve_doctor_home(Some(tmp.clone())).expect("bootstrap the home");
        // Network-free: relay_url is unparseable and no mints are configured.
        home.config.relay_url = "not-a-relay-url".into();
        home.config.accepted_mints = Vec::new();
        home.config.seller = Some(seller_for_agents(
            vec!["claude".into()],
            vec!["claude-agent-acp".into()],
        ));
        assert!(
            !hook_only_seat(&home),
            "precondition: a seat that runs jobs in our environment"
        );

        let skewed = || {
            checks::fold_nix(
                false,
                Some(std::path::PathBuf::from(
                    "/nix/var/nix/profiles/default/bin/nix",
                )),
            )
        };
        let probes: [fn() -> Check; 2] = [|| checks::fold_nix(false, None), skewed];
        for probe in probes {
            let results = run_checks(build_checks_with_nix_probe(&home, false, probe));
            let nix = results
                .iter()
                .find(|c| c.name == "nix")
                .unwrap_or_else(|| panic!("the gate registry carries a nix row: {results:?}"));
            assert_eq!(
                nix.status,
                Status::Warn,
                "seller seat, no nix: {}",
                nix.render()
            );
            assert!(
                !results
                    .iter()
                    .any(|c| c.status == Status::Fail && c.name == "nix"),
                "nix must never be a blocking row"
            );

            let mut out = Vec::new();
            let mut err = Vec::new();
            let gate = run_readiness_with_retry(
                || run_checks(environment_checks_for(&home, probe)),
                READINESS_MAX_ATTEMPTS,
                readiness_backoff,
                |_| panic!("a missing nix is never retried"),
                &mut out,
                &mut err,
            );
            let (out, err) = (
                String::from_utf8(out).unwrap(),
                String::from_utf8(err).unwrap(),
            );
            assert_eq!(
                gate,
                Ok(()),
                "a nix-less seller seat must boot; out={out} err={err}"
            );
            assert!(out.contains("WARN nix"), "{out}");
            assert!(out.contains("starting seller"), "{out}");
            assert!(!err.contains("REFUSING"), "{err}");
        }

        // A hook-only seat keeps the SKIP row it had (no job runs in an environment of ours).
        home.config.seller = Some(seller_for_agents(vec!["my-hook".into()], Vec::new()));
        let argv = vec!["sh".into(), "-c".into(), "cat >/dev/null".into()];
        home.config.agents.insert(
            "my-hook".into(),
            maxplayer_core::home::AgentPresetConfig::hook(argv),
        );
        assert!(hook_only_seat(&home), "precondition: every agent is a hook");
        let hook = run_checks(environment_checks_for(&home, || {
            checks::fold_nix(false, None)
        }));
        assert_eq!(hook.len(), 1);
        assert_eq!(hook[0].status, Status::Skip, "{}", hook[0].render());

        std::fs::remove_dir_all(&tmp).ok();
    }

    // `--skip-doctor` skips the whole gate again: no nix check runs under it (#745 had narrowed
    // the bypass to nix). Network-free: nothing is probed at all.
    #[cfg(feature = "acp")]
    #[test]
    fn skip_doctor_runs_no_check_not_even_nix() {
        let tmp = std::env::temp_dir().join(format!(
            "maxplayer-doctor-skip-doctor-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut home = resolve_doctor_home(Some(tmp.clone())).expect("bootstrap the home");
        home.config.relay_url = "not-a-relay-url".into();
        home.config.accepted_mints = Vec::new();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let gate = sell_readiness_gate(&home, false, true, &mut out, &mut err);
        let (out, err) = (
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        );
        assert_eq!(gate, Ok(()), "out={out} err={err}");
        assert!(
            out.is_empty(),
            "no check row is printed under --skip-doctor: {out}"
        );
        assert!(err.contains("bypassed"), "{err}");
        assert!(
            !err.contains("nix"),
            "the bypass no longer mentions a nix exception: {err}"
        );
        std::fs::remove_dir_all(&tmp).ok();
    }

    // RED-PROVE (wiring): nix is part of the ONE registry both `maxplayer doctor` and the boot
    // gate run — drop the `environment_checks_for` head from `build_checks` and this goes red.
    // The nix result's status is machine-dependent (the CI box has nix, a bare box does not), so
    // only presence is asserted. Network-free: relay_url is unparseable and no mints are configured.
    #[cfg(feature = "wallet")]
    #[test]
    fn nix_check_is_wired_into_the_shared_registry() {
        let tmp = std::env::temp_dir().join(format!(
            "maxplayer-doctor-nix-745-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut home = resolve_doctor_home(Some(tmp.clone())).expect("bootstrap the home");
        home.config.relay_url = "not-a-relay-url".into();
        home.config.accepted_mints = Vec::new();

        let results = run_checks(build_checks(&home, false));
        assert!(
            results.iter().any(|c| c.name == "nix"),
            "build_checks must carry the nix check; got: {:?}",
            results.iter().map(Check::render).collect::<Vec<_>>()
        );

        std::fs::remove_dir_all(&tmp).ok();
    }

    // A leftover standalone `maxplayer-trade` on PATH is a WARN naming the file (never a FAIL: it
    // does not change the exit); a non-executable file of that name, or none, passes.
    #[test]
    fn obsolete_maxplayer_trade_on_path_is_a_warning() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "maxplayer-doctor-obsolete-trade-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let (with, without) = (dir.join("with"), dir.join("without"));
        std::fs::create_dir_all(&with).unwrap();
        std::fs::create_dir_all(&without).unwrap();
        let path = |dirs: &[&std::path::Path]| Some(std::env::join_paths(dirs).unwrap());

        let none = checks::check_obsolete_trade_binary_in(path(&[&without]));
        assert_eq!(none.status, Status::Pass, "{}", none.render());

        let bin = with.join("maxplayer-trade");
        std::fs::write(&bin, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o644)).unwrap();
        let not_exec = checks::check_obsolete_trade_binary_in(path(&[&without, &with]));
        assert_eq!(not_exec.status, Status::Pass, "{}", not_exec.render());

        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let found = checks::check_obsolete_trade_binary_in(path(&[&without, &with]));
        assert_eq!(found.status, Status::Warn, "{}", found.render());
        let rendered = found.render();
        assert!(rendered.contains(&bin.display().to_string()), "{rendered}");
        assert!(rendered.contains("maxplayer trade"), "{rendered}");
        assert_eq!(exit_code(&[found]), SUCCESS, "a leftover binary must not fail doctor");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // Buying never uses nix: on a home with no [seller] the doctor REPORT shows a missing nix as
    // SKIP (both miss variants), never WARN or FAIL, and a working nix keeps its PASS. Pure, so it
    // is red-provable on any box — drop the fold and the two misses stay WARN.
    #[test]
    fn nix_for_buyer_home_skips_a_missing_nix_and_keeps_a_pass() {
        let pass = checks::nix_for_buyer_home(checks::fold_nix(true, None));
        assert_eq!(pass.status, Status::Pass, "{}", pass.render());

        let skewed = std::path::PathBuf::from("/nix/var/nix/profiles/default/bin/nix");
        for (failed, skew) in [(checks::fold_nix(false, None), false), (checks::fold_nix(false, Some(skewed)), true)] {
            assert_eq!(failed.status, Status::Warn, "precondition: the seller row's verdict is WARN");
            let reported = checks::nix_for_buyer_home(failed);
            assert_eq!(reported.status, Status::Skip, "{}", reported.render());
            assert_eq!(reported.name, "nix");
            let rendered = reported.render();
            assert!(rendered.contains("no [seller] section"), "{rendered}");
            // The PATH-skew diagnosis survives the fold: an installed-but-off-PATH nix is never
            // reported to a buyer as "install it" (advisor r1, #1312).
            assert_eq!(rendered.contains("do NOT reinstall"), skew, "{rendered}");
            assert_eq!(rendered.contains("nix IS installed"), skew, "{rendered}");
            assert!(
                rendered.contains("`maxplayer seller serve` starts without it") && rendered.contains("optional"),
                "says nix is optional for selling too: {rendered}"
            );
            assert!(!rendered.contains("refuses"), "no requirement wording left: {rendered}");
            assert!(
                rendered.contains("curl -fsSL https://install.determinate.systems/nix | sh -s -- install"),
                "says how to add it: {rendered}"
            );
            assert_eq!(exit_code(&[reported]), SUCCESS, "a buyer's missing nix must not fail the exit");
        }
    }

    // Wiring, end to end through the doctor path: `run_doctor_with_nix_probe` is everything
    // `maxplayer doctor` runs (home load from disk, registry choice, render, exit) with only the
    // nix probe replaced by a real missing-nix verdict, so this holds on a box where nix works. A
    // buyer home must render nix as SKIP; a home with [seller] as WARN (advisory, never FAIL).
    // Red-proof: point the doctor path back at `build_checks`, or make `build_report_checks` skip
    // the fold for buyer homes, and the buyer assertions fail.
    #[cfg(feature = "wallet")]
    #[test]
    fn doctor_report_scopes_the_nix_failure_to_seller_homes() {
        let tmp = std::env::temp_dir().join(format!(
            "maxplayer-doctor-nix-buyer-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut home = resolve_doctor_home(Some(tmp.clone())).expect("bootstrap the home");
        // Network-free, as in nix_check_is_wired_into_the_shared_registry, but on disk: the doctor
        // path reloads the home from config.toml.
        maxplayer_core::home::save_config(&mut home, |config| {
            config.relay_url = "not-a-relay-url".into();
            config.accepted_mints = Vec::new();
        })
        .expect("write a network-free config");
        assert!(home.config.seller.is_none(), "precondition: a fresh home has no [seller]");

        let doctor = |root: &std::path::Path| {
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let code = run_doctor_with_nix_probe(
                Some(root.to_path_buf()),
                || checks::fold_nix(false, None),
                &mut out,
                &mut err,
            );
            (code, String::from_utf8(out).unwrap())
        };
        let nix_line = |report: &str| {
            report
                .lines()
                .find(|line| line.split_whitespace().nth(1) == Some("nix"))
                .map(str::to_owned)
                .unwrap_or_else(|| panic!("the report carries a nix line: {report}"))
        };

        let (_, buyer) = doctor(&tmp);
        let buyer_nix = nix_line(&buyer);
        assert!(buyer_nix.starts_with("SKIP nix"), "buyer home: {buyer_nix}");
        assert!(buyer_nix.contains("no [seller] section"), "buyer home: {buyer_nix}");
        // The report (and only the report) carries the leftover-maxplayer-trade row.
        assert!(buyer.contains("obsolete maxplayer-trade"), "doctor report: {buyer}");
        // ...and the two version rows: maxplayer itself (on every home) and the installed mint.
        assert!(buyer.contains("maxplayer version"), "doctor report: {buyer}");
        assert!(buyer.contains("maxplayer-mint version"), "doctor report: {buyer}");
        // ...and whether a daemon on this home runs an older binary.
        assert!(buyer.contains("running daemons"), "doctor report: {buyer}");

        maxplayer_core::home::save_config(&mut home, |config| {
            config.seller = Some(seller_for_agents(vec!["claude".into()], vec!["claude-agent-acp".into()]));
        })
        .expect("write a [seller] section");
        let (code, seller) = doctor(&tmp);
        let seller_nix = nix_line(&seller);
        assert!(
            seller_nix.starts_with("WARN nix"),
            "seller home: {seller_nix}"
        );
        // The network-free config makes other rows FAIL, so the exit says nothing about nix; the
        // point is that no FAIL row is the nix one.
        let _ = code;
        assert!(
            !seller.lines().any(|l| l.starts_with("FAIL nix")),
            "seller home: {seller}"
        );

        // A hook-only seat: `seller serve` boots past the missing nix (the gate's SKIP row), so
        // `doctor` must report the same row, not FAIL. Red-proof: drop the hook-only arm from
        // `build_report_checks` and this reads "FAIL nix".
        maxplayer_core::home::save_config(&mut home, |config| {
            config.seller = Some(seller_for_agents(vec!["my-hook".into()], Vec::new()));
            let argv = vec!["sh".into(), "-c".into(), "cat >/dev/null".into()];
            config
                .agents
                .insert("my-hook".into(), maxplayer_core::home::AgentPresetConfig::hook(argv));
        })
        .expect("write a hook-only [seller]");
        assert!(hook_only_seat(&home), "precondition: every agent is a hook");
        let (_, hook) = doctor(&tmp);
        let hook_nix = nix_line(&hook);
        assert!(hook_nix.starts_with("SKIP nix"), "hook-only seat: {hook_nix}");
        let gate_nix = run_checks(environment_checks_for(&home, || checks::fold_nix(false, None)))
            .iter()
            .find(|c| c.name == "nix")
            .map(Check::render)
            .expect("the gate carries a nix row");
        assert_eq!(hook_nix, gate_nix, "doctor and the seller boot gate agree on nix");

        std::fs::remove_dir_all(&tmp).ok();
    }

    // A seat with a [sandbox] section (docker or launcher mode) runs every job inside the sandbox,
    // so the HOST nix is not applicable there: the seller boot gate and `maxplayer doctor` both show
    // SKIP nix even when the host probe fails, and the gate boots. Drives the gate's real registry
    // (`build_checks_with_nix_probe`) and the doctor's real path (`run_doctor_with_nix_probe`, home
    // reloaded from config.toml) with an injected failing probe, so it holds on a box where nix
    // works. Red-proof: drop the [sandbox] arm from `environment_checks_for` and every row reads
    // "WARN nix".
    #[cfg(feature = "wallet")]
    #[test]
    fn sandboxed_seat_skips_the_host_nix_row_and_boots() {
        use maxplayer_core::home::{SandboxConfig, SandboxMode};
        let tmp = std::env::temp_dir().join(format!(
            "maxplayer-doctor-nix-sandboxed-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut home = resolve_doctor_home(Some(tmp.clone())).expect("bootstrap the home");
        let failing = || checks::fold_nix(false, None);
        let nix_line = |report: &str| {
            report
                .lines()
                .find(|line| line.split_whitespace().nth(1) == Some("nix"))
                .map(str::to_owned)
                .unwrap_or_else(|| panic!("the report carries a nix line: {report}"))
        };
        let sandboxes = [
            (
                "docker",
                SandboxConfig {
                    mode: SandboxMode::Docker,
                    image: Some("maxplayer/sandbox:test".into()),
                    ..Default::default()
                },
            ),
            (
                "launcher",
                SandboxConfig {
                    mode: SandboxMode::Launcher,
                    launcher: vec!["env".into()],
                    ..Default::default()
                },
            ),
        ];
        for (label, sandbox) in sandboxes {
            // Network-free, and on disk: the doctor path reloads the home from config.toml.
            maxplayer_core::home::save_config(&mut home, |config| {
                config.relay_url = "not-a-relay-url".into();
                config.accepted_mints = Vec::new();
                config.seller = Some(seller_for_agents(
                    vec!["claude".into()],
                    vec!["claude-agent-acp".into()],
                ));
                config.sandbox = Some(sandbox);
            })
            .expect("write a sandboxed [seller]");
            assert!(
                !hook_only_seat(&home),
                "precondition ({label}): not a hook-only seat"
            );

            // The boot gate's registry, with a host nix probe that fails.
            let results = run_checks(build_checks_with_nix_probe(&home, false, failing));
            let nix = results
                .iter()
                .find(|c| c.name == "nix")
                .unwrap_or_else(|| panic!("{label}: the gate registry carries a nix row"));
            assert_eq!(nix.status, Status::Skip, "{label}: {}", nix.render());
            let gate_nix = nix.render();
            assert!(
                gate_nix.contains("jobs run inside [sandbox]")
                    && gate_nix.contains("seat capability probe at boot"),
                "{label}: {gate_nix}"
            );

            // ...and the gate boots over that row.
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let gate = run_readiness_with_retry(
                || run_checks(environment_checks_for(&home, failing)),
                READINESS_MAX_ATTEMPTS,
                readiness_backoff,
                |_| panic!("a nix row is never retried"),
                &mut out,
                &mut err,
            );
            let (out, err) = (
                String::from_utf8(out).unwrap(),
                String::from_utf8(err).unwrap(),
            );
            assert_eq!(gate, Ok(()), "{label}: out={out} err={err}");
            assert!(out.contains("SKIP nix"), "{label}: {out}");
            assert!(out.contains("starting seller"), "{label}: {out}");

            // The doctor report renders the very same row.
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let _ = run_doctor_with_nix_probe(Some(tmp.clone()), failing, &mut out, &mut err);
            let report = String::from_utf8(out).unwrap();
            assert_eq!(
                nix_line(&report),
                gate_nix,
                "{label}: doctor and the seller boot gate agree on nix"
            );
        }

        // Control: the same seller home without [sandbox] keeps the WARN.
        maxplayer_core::home::save_config(&mut home, |config| config.sandbox = None)
            .expect("drop [sandbox]");
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let _ = run_doctor_with_nix_probe(Some(tmp.clone()), failing, &mut out, &mut err);
        let unsandboxed = nix_line(&String::from_utf8(out).unwrap());
        assert!(
            unsandboxed.starts_with("WARN nix"),
            "no [sandbox]: {unsandboxed}"
        );

        std::fs::remove_dir_all(&tmp).ok();
    }

    #[cfg(feature = "wallet")]
    #[test]
    fn doctor_version_rows_keep_the_mint_upgrade_and_the_maxplayer_update_apart() {
        use crate::mint_cli::{Latest, Relation, VersionNotice};
        let this = env!("CARGO_PKG_VERSION");
        let notice = |relation: Relation| VersionNotice {
            path: std::path::PathBuf::from("/b/maxplayer-mint"),
            line: Some("maxplayer-mint x (y)".into()),
            relation,
        };
        // (a) the mint row: local only.
        let none = checks::check_mint_version_from(None);
        assert_eq!(none.status, Status::Skip, "{}", none.render());
        let current = checks::check_mint_version_from(Some(notice(Relation::Same)));
        assert_eq!(current.status, Status::Pass, "{}", current.render());
        let older = checks::check_mint_version_from(Some(notice(Relation::Older("0.0.1".into()))));
        assert_eq!(older.status, Status::Warn, "{}", older.render());
        assert!(older.render().contains("maxplayer mint upgrade --bin-dir /b"), "{}", older.render());
        // A pre-0.8.0 mint answers no `--version`: `upgrade` refuses it, so the fix is install --force.
        let silent = checks::check_mint_version_from(Some(VersionNotice {
            line: None,
            ..notice(Relation::Unknown)
        }));
        assert_eq!(silent.status, Status::Warn, "{}", silent.render());
        let text = silent.render();
        assert!(
            text.contains("/b/maxplayer-mint did not report a version"),
            "{text}"
        );
        assert!(text.contains("older than 0.8.0"), "{text}");
        assert!(
            text.contains("`maxplayer mint install --force --bin-dir /b`"),
            "{text}"
        );
        assert!(!text.contains("maxplayer mint upgrade --bin-dir"), "{text}");

        // (b) the maxplayer row: no mint involved at all.
        let up_to_date = checks::check_maxplayer_version_from(Latest::Found(this.into()));
        // Ahead of the latest stable: a pass. A pre-release (an rc) says what it is, never "is
        // newer", which read like an update notice in rc-testing.
        let ahead = checks::check_maxplayer_version_from(Latest::Found("0.0.1".into()));
        assert_eq!(ahead.status, Status::Pass, "{}", ahead.render());
        let text = ahead.render();
        if this.contains('-') {
            assert!(
                text.contains(&format!(
                    "maxplayer 0.0.1 (latest stable; this is {this}, a pre-release)"
                )),
                "{text}"
            );
            assert!(!text.contains("is newer"), "{text}");
        } else {
            assert!(
                text.contains(&format!("(this maxplayer, {this}, is newer)")),
                "{text}"
            );
        }
        assert_eq!(up_to_date.status, Status::Pass, "{}", up_to_date.render());
        // A failed check is shown, never a failure; --offline is shown as not checked.
        let failed = checks::check_maxplayer_version_from(Latest::Failed("timed out".into()));
        assert_eq!(failed.status, Status::Pass, "{}", failed.render());
        assert!(failed.render().contains("could not check (timed out)"), "{}", failed.render());
        let offline = checks::check_maxplayer_version_from(Latest::NotChecked("--offline".into()));
        assert_eq!(offline.status, Status::Pass, "{}", offline.render());
        assert!(offline.render().contains("not checked (--offline)"), "{}", offline.render());
        let newer = checks::check_maxplayer_version_from(Latest::Found("999.0.0".into()));
        assert_eq!(newer.status, Status::Warn, "{}", newer.render());
        let text = newer.render();
        assert!(text.contains(&format!("maxplayer 999.0.0 is available (you have {this})")), "{text}");
        assert!(text.contains("update it with `maxplayer update`"), "{text}");
        assert!(!text.to_lowercase().contains("mint"), "the maxplayer update names no mint: {text}");
        assert_eq!(exit_code(&[older, newer]), SUCCESS, "advisory only");
    }

    // Versioned skills: the row is advisory in every outcome.
    #[cfg(feature = "wallet")]
    #[test]
    fn skill_versions_row_is_advisory() {
        use crate::skill::pages::Page;
        use crate::skill::versions::{Applied, AppliedSkill, parse_version};
        let root = std::path::Path::new("/h");
        let setup = |version: &str| {
            [Page {
                dir: "team-setup".to_owned(),
                name: "maxplayer-team-setup".to_owned(),
                description: String::new(),
                version: parse_version(version).unwrap(),
                text: "",
            }]
        };
        let check = checks::check_skill_versions_from;
        let mut applied = Applied::default();
        applied.skills.insert(
            "maxplayer-team-setup".to_owned(),
            AppliedSkill {
                version: parse_version("2026-12-17.1").unwrap(),
                recorded_at: None,
            },
        );

        let nothing = check(root, Ok(Applied::default()), false, &setup("2026-12-17.1"));
        assert_eq!(nothing.status, Status::Skip, "{}", nothing.render());

        // In a team with nothing recorded: set up before versions, so it is told once; anything
        // recorded hands over to the normal comparison.
        let unrecorded_member = check(root, Ok(Applied::default()), true, &setup("2026-12-17.1"));
        assert_eq!(unrecorded_member.status, Status::Warn, "{}", unrecorded_member.render());
        let text = unrecorded_member.render();
        assert!(text.contains("run `maxplayer skill show team-setup`"), "{text}");
        assert!(
            text.contains("maxplayer skill applied maxplayer-team-setup <version>"),
            "{text}"
        );

        let current = check(root, Ok(applied.clone()), true, &setup("2026-12-17.1"));
        assert_eq!(current.status, Status::Pass, "{}", current.render());

        let newer = check(root, Ok(applied.clone()), false, &setup("2026-12-18.1"));
        assert_eq!(newer.status, Status::Warn, "{}", newer.render());
        let text = newer.render();
        assert!(
            text.contains("maxplayer-team-setup 2026-12-17.1 → 2026-12-18.1"),
            "{text}"
        );
        assert!(text.contains("maxplayer skill check"), "{text}");

        let gone = check(root, Ok(applied), false, &[]);
        assert_eq!(gone.status, Status::Warn, "{}", gone.render());
        assert!(
            gone.render().contains("maxplayer-team-setup 2026-12-17.1 is not in this maxplayer"),
            "{}",
            gone.render()
        );

        let corrupt = check(root, Err("bad json".into()), false, &[]);
        assert_eq!(corrupt.status, Status::Warn, "{}", corrupt.render());
        assert!(corrupt.render().contains("/h/skills.json"));

        assert_eq!(
            exit_code(&[nothing, unrecorded_member, current, newer, gone, corrupt]),
            SUCCESS,
            "advisory only"
        );
    }

    // An upgrade replaces the file, not the running daemons. Doctor names each daemon on this home
    // still running an older binary, and says what it could not check.
    #[cfg(feature = "wallet")]
    #[test]
    fn running_daemons_are_compared_with_this_binary() {
        use checks::{Exe, Problem, RunningDaemon, check_running_daemons_from};
        let this = maxplayer_core::version();
        let daemon = |role, pid, version: Option<&str>, exe| RunningDaemon {
            role,
            pid,
            version: version.map(str::to_owned),
            exe,
            problem: None,
        };
        let none = check_running_daemons_from(this, &[]);
        assert_eq!(none.status, Status::Pass, "{}", none.render());
        let current = check_running_daemons_from(
            this,
            &[daemon("buyer", Some(10), Some(this), Exe::This), daemon("seller", Some(11), None, Exe::This)],
        );
        assert_eq!(current.status, Status::Pass, "{}", current.render());
        assert!(current.render().contains(&format!("buyer daemon pid 10 ({this})")), "{}", current.render());
        assert!(current.render().contains("seller daemon pid 11 (started from this binary's file)"), "{}", current.render());
        // The same version from another install is current.
        let elsewhere = check_running_daemons_from(this, &[daemon("buyer", Some(10), Some(this), Exe::Other("/x".into()))]);
        assert_eq!(elsewhere.status, Status::Pass, "{}", elsewhere.render());

        let older = check_running_daemons_from(this, &[daemon("buyer", Some(10), Some("0.0.1"), Exe::This)]);
        assert_eq!(older.status, Status::Warn, "{}", older.render());
        let text = older.render();
        assert!(text.contains(&format!("buyer daemon pid 10 runs 0.0.1; this binary is maxplayer {this}")), "{text}");
        assert!(text.contains("unrecorded_confirmed_awards: []") && !text.contains("seller drain"), "a buyer-only hint: {text}");
        assert!(text.contains("0.8.2 and later"), "{text}");
        let newer = check_running_daemons_from(this, &[daemon("buyer", Some(10), Some("999.0.0"), Exe::Other("/x".into()))]);
        assert_eq!(newer.status, Status::Pass, "a newer daemon is not told to downgrade: {}", newer.render());
        assert!(newer.render().contains("newer than this binary"), "{}", newer.render());
        // Same version string, but its file was replaced (a rebuilt release candidate): stale.
        let rebuilt = check_running_daemons_from(this, &[daemon("buyer", Some(10), Some(this), Exe::Replaced)]);
        assert_eq!(rebuilt.status, Status::Warn, "{}", rebuilt.render());

        let replaced = check_running_daemons_from(this, &[daemon("seller", Some(11), None, Exe::Replaced)]);
        assert_eq!(replaced.status, Status::Warn, "{}", replaced.render());
        let text = replaced.render();
        assert!(text.contains("seller daemon pid 11 runs a binary that has since been replaced"), "{text}");
        assert!(text.contains("maxplayer seller drain") && !text.contains("pending_award_attempts"), "a seller-only hint: {text}");
        let other = check_running_daemons_from(this, &[daemon("seller", Some(11), None, Exe::Other("/opt/old/maxplayer".into()))]);
        assert_eq!(other.status, Status::Warn, "{}", other.render());
        assert!(other.render().contains("started from /opt/old/maxplayer, not from this binary's file"), "{}", other.render());
        let unknown = check_running_daemons_from(this, &[daemon("seller", Some(11), None, Exe::Unknown)]);
        assert_eq!(unknown.status, Status::Pass, "{}", unknown.render());
        assert!(unknown.render().contains("version not readable"), "{}", unknown.render());

        // A buyer that did not answer does not hide a stale seller after it.
        let silent = RunningDaemon { problem: Some(Problem::NoAnswer("did not answer `status` within 3 s".into())), ..daemon("buyer", None, None, Exe::Unknown) };
        let both = check_running_daemons_from(this, &[silent, daemon("seller", Some(11), None, Exe::Replaced)]);
        assert_eq!(both.status, Status::Warn, "{}", both.render());
        let text = both.render();
        assert!(text.contains("buyer daemon did not answer `status` within 3 s"), "{text}");
        assert!(text.contains("seller daemon pid 11 runs a binary that has since been replaced"), "{text}");
        assert!(text.contains("busy buyer daemon"), "{text}");
        let hidden = RunningDaemon { problem: Some(Problem::NotVisible("holds the seller lock, but its process is not visible from here".into())), ..daemon("seller", None, None, Exe::Unknown) };
        let hidden = check_running_daemons_from(this, &[hidden]);
        assert_eq!(hidden.status, Status::Warn, "{}", hidden.render());
        assert!(hidden.render().contains("not visible from here"), "{}", hidden.render());
        assert!(!hidden.render().contains("busy buyer"), "{}", hidden.render());
        // A problem is reported whatever the version or file says: a current version from a pid not
        // visible here, and a reply without a version from a process started from this binary.
        let unconfirmed = RunningDaemon {
            problem: Some(Problem::NotVisible("reports pid 1, which does not hold its lock from here".into())),
            ..daemon("buyer", None, Some(this), Exe::Unknown)
        };
        let unconfirmed = check_running_daemons_from(this, &[unconfirmed]);
        assert_eq!(unconfirmed.status, Status::Warn, "{}", unconfirmed.render());
        assert!(unconfirmed.render().contains("reports pid 1, which does not hold its lock"), "{}", unconfirmed.render());
        assert!(!unconfirmed.render().contains("busy buyer"), "only a timeout reads as busy: {}", unconfirmed.render());
        let versionless = RunningDaemon {
            problem: Some(Problem::BadAnswer("answered `status` without a version".into())),
            ..daemon("buyer", Some(10), None, Exe::This)
        };
        let versionless = check_running_daemons_from(this, &[versionless]);
        assert_eq!(versionless.status, Status::Warn, "{}", versionless.render());
        assert!(!versionless.render().contains("started from this binary"), "{}", versionless.render());
        assert!(versionless.render().contains("maxplayer buyer status"), "{}", versionless.render());
        assert_eq!(exit_code(&[older, replaced, both, hidden]), SUCCESS, "advisory only");
    }

    /// The process that took the lock is gone and one that inherited it holds it, so the kernel names
    /// no process that is visible here: what another user's or container's `team watch` looks like.
    #[test]
    #[cfg(all(feature = "wallet", target_os = "linux"))]
    fn a_team_watch_that_is_not_visible_from_here_is_no_pass() {
        let home = tempfile::tempdir().unwrap();
        let team = home.path().join("team");
        std::fs::create_dir(&team).unwrap();
        let mut holder = std::process::Command::new("sh");
        holder.args(["-c", "exec 9>watch.lock; flock 9; echo locked; exec sleep 60"]);
        holder.current_dir(&team).stdout(std::process::Stdio::piped());
        let mut holder = Reaped(holder.spawn().unwrap());
        let mut line = String::new();
        std::io::BufRead::read_line(&mut std::io::BufReader::new(holder.0.stdout.take().unwrap()), &mut line).unwrap();
        assert_eq!(line, "locked\n");
        let row = checks::check_running_daemons(home.path());
        assert_eq!(row.status, Status::Warn, "{}", row.render());
        assert!(row.render().contains("team watch daemon holds its lock, but its process is not visible"), "{}", row.render());
        assert!(row.render().contains("check the version where it runs"), "{}", row.render());
    }

    /// A child process killed and reaped when dropped, so a failed assertion leaves nothing running.
    #[cfg(all(feature = "wallet", target_os = "linux"))]
    struct Reaped(std::process::Child);
    #[cfg(all(feature = "wallet", target_os = "linux"))]
    impl Drop for Reaped {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// The `/proc/<pid>/exe` read: a running copy of a binary reads as another file; once the copy
    /// is deleted (what an upgrade does to the old binary) it reads as replaced; this test process
    /// reads as this binary.
    #[cfg(all(feature = "wallet", target_os = "linux"))]
    #[test]
    fn a_process_is_compared_with_this_binary_by_its_file() {
        use checks::{Exe, exe_of};
        let sleep = std::env::var_os("PATH")
            .and_then(|paths| std::env::split_paths(&paths).map(|dir| dir.join("sleep")).find(|p| p.is_file()))
            .unwrap_or_else(|| "/bin/sleep".into());
        let dir = tempfile::tempdir().unwrap();
        let copy = dir.path().join("sleep");
        // Written by a child process, never through a descriptor of this one: a test thread that
        // forks meanwhile would carry that writer into its child and make the exec below fail
        // with ETXTBSY (see `test_exec`).
        crate::test_exec::write_executable(&copy, std::fs::read(&sleep).unwrap());
        let child = Reaped(std::process::Command::new(&copy).arg("30").spawn().unwrap());
        let pid = child.0.id();
        // `spawn` returns once the child's exec has let go of this process's memory, which the
        // kernel does just BEFORE it switches the child to the new program: for that moment
        // `/proc/<pid>/exe` still names this binary. Wait until the link itself names something
        // else (exec's own next step; bounded), so both reads inside `exe_of` see the new program
        // and a copy that really reads as this binary still fails below at once.
        let this_binary = std::fs::read_link("/proc/self/exe").unwrap();
        let child_exe = format!("/proc/{pid}/exe");
        let switched_by = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::fs::read_link(&child_exe).ok().as_ref() == Some(&this_binary) && std::time::Instant::now() < switched_by {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        match exe_of(pid) {
            Exe::Other(path) => assert!(path.ends_with("/sleep"), "{path}"),
            other => panic!("a copy reads as another file, got {other:?}"),
        }
        std::fs::remove_file(&copy).unwrap();
        assert_eq!(exe_of(pid), Exe::Replaced);
        drop(child);
        assert_eq!(exe_of(std::process::id()), Exe::This);
    }

    /// Take the seller lock again right after dropping it. Dropping closes our descriptor, but the
    /// flock is released only when no copy of that descriptor is left open, and a sibling test thread
    /// that forks while we hold it gives its half-started child a copy until the child execs. Under
    /// load that outlasts `HomeLock::acquire`'s own ~10 ms retry, and the test failed with
    /// `Held { path: …/seller.lock, holder: None }` (main, run 46672645450). Nothing else in this
    /// test holds the lock, so a refusal that persists for 5 s is still a failure.
    #[cfg(feature = "wallet")]
    fn reacquire_seller_lock(
        path: &std::path::Path,
    ) -> maxplayer_core::seller_node::lock::HomeLock {
        use maxplayer_core::seller_node::lock::{HomeLock, LockError};
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            match HomeLock::acquire(path) {
                Ok(lock) => return lock,
                Err(LockError::Held { .. }) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(error) => panic!("taking the seller lock again: {error:?}"),
            }
        }
    }

    /// The real entry: a seller lock held by a seller that recorded no pid (older than #1299, or
    /// still booting), one held and recorded, and a buyer socket that holds the buyer lock and answers
    /// `status` with an older version, are all found and reported.
    #[cfg(feature = "wallet")]
    #[test]
    fn doctor_finds_the_daemons_running_on_a_home() {
        use std::io::{BufRead, BufReader, Write};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let idle = checks::check_running_daemons(root);
        assert_eq!(idle.status, Status::Pass, "{}", idle.render());
        assert!(idle.render().contains("no buyer or seller daemon"), "{}", idle.render());
        #[cfg(target_os = "linux")]
        let this_file = "(started from this binary's file)";
        #[cfg(not(target_os = "linux"))]
        let this_file = "(version not readable from here)";
        let me = std::process::id();

        let seller_lock = root.join(maxplayer_core::seller_node::LOCK_FILE);
        let unrecorded = maxplayer_core::seller_node::lock::HomeLock::acquire(&seller_lock).unwrap();
        let found = checks::check_running_daemons(root);
        assert!(!found.render().contains("no buyer or seller daemon"), "a seller that recorded no pid is found: {}", found.render());
        #[cfg(target_os = "linux")]
        assert!(found.render().contains(&format!("seller daemon pid {me} {this_file}")), "the kernel lock table names it: {}", found.render());
        drop(unrecorded);

        let seller = reacquire_seller_lock(&seller_lock);
        seller.record_pid().unwrap();
        let found = checks::check_running_daemons(root);
        assert_eq!(found.status, Status::Pass, "{}", found.render());
        assert!(found.render().contains(&format!("seller daemon pid {me} {this_file}")), "{}", found.render());

        let lock = std::fs::File::create(root.join(maxplayer_core::buyer::LOCK_FILE)).unwrap();
        lock.lock().unwrap();
        let listener = std::os::unix::net::UnixListener::bind(root.join(maxplayer_core::buyer::SOCKET_FILE)).unwrap();
        // `serving` connects once without a request (its liveness probe); the next connection is
        // the `status` call.
        let server = std::thread::spawn(move || {
            for _ in 0..2 {
                let (stream, _) = listener.accept().unwrap();
                let mut line = String::new();
                BufReader::new(&stream).read_line(&mut line).unwrap();
                if line.is_empty() {
                    continue;
                }
                assert!(line.contains("\"status\""), "{line}");
                let reply = serde_json::json!({"id": 1, "result": {"pid": me, "version": "0.0.1"}});
                (&stream).write_all(format!("{reply}\n").as_bytes()).unwrap();
                return;
            }
            panic!("no status request");
        });
        let old = checks::check_running_daemons(root);
        server.join().unwrap();
        assert_eq!(old.status, Status::Warn, "{}", old.render());
        assert!(old.render().contains(&format!("buyer daemon pid {me} runs 0.0.1")), "{}", old.render());
        drop((seller, lock));
    }

    /// The buyer daemon's answers, through the real socket: a current daemon, an RPC error, a reply
    /// without a version, a pid that does not hold its lock here, and no answer at all are each
    /// reported as such.
    #[cfg(feature = "wallet")]
    #[test]
    fn doctor_reports_what_a_buyer_daemon_answers() {
        use checks::{Problem, buyer_daemon};
        use std::io::{BufRead, BufReader, Write};
        let me = std::process::id();
        let this = maxplayer_core::version();
        let ask = |reply: Option<serde_json::Value>| {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().to_path_buf();
            let lock = std::fs::File::create(root.join(maxplayer_core::buyer::LOCK_FILE)).unwrap();
            lock.lock().unwrap();
            let listener = std::os::unix::net::UnixListener::bind(root.join(maxplayer_core::buyer::SOCKET_FILE)).unwrap();
            // `serving` connects once without a request; the next connection is the `status` call.
            let server = std::thread::spawn(move || {
                for _ in 0..2 {
                    let (stream, _) = listener.accept().unwrap();
                    let mut line = String::new();
                    BufReader::new(&stream).read_line(&mut line).unwrap();
                    if line.is_empty() {
                        continue;
                    }
                    match reply {
                        Some(reply) => (&stream).write_all(format!("{reply}\n").as_bytes()).unwrap(),
                        // Silent: hold the connection until the client gives up and closes it.
                        None => {
                            let _ = BufReader::new(&stream).read_line(&mut String::new());
                        }
                    }
                    return;
                }
                panic!("no status request");
            });
            let found = buyer_daemon(&root, std::time::Duration::from_millis(300));
            server.join().unwrap();
            drop((lock, dir));
            found.expect("a buyer daemon holds the home")
        };
        let current = ask(Some(serde_json::json!({"id": 1, "result": {"pid": me, "version": this}})));
        assert_eq!((current.pid, current.version.as_deref(), current.problem), (Some(me), Some(this), None));

        let error = ask(Some(serde_json::json!({"id": 1, "error": {"code": -32000, "message": "store locked"}})));
        assert_eq!(error.problem, Some(Problem::BadAnswer("answered `status` with an error: store locked".into())));

        let versionless = ask(Some(serde_json::json!({"id": 1, "result": {"pid": me}})));
        assert_eq!(versionless.pid, Some(me));
        assert_eq!(versionless.problem, Some(Problem::BadAnswer("answered `status` without a version".into())));

        // Pid 1 never holds this temp home's lock (and is not ours to inspect).
        let elsewhere = ask(Some(serde_json::json!({"id": 1, "result": {"pid": 1, "version": this}})));
        assert_eq!(elsewhere.pid, None, "an unconfirmed pid is not inspected");
        assert!(matches!(&elsewhere.problem, Some(Problem::NotVisible(text)) if text.contains("reports pid 1")), "{:?}", elsewhere.problem);

        let silent = ask(None);
        assert!(matches!(&silent.problem, Some(Problem::NoAnswer(text)) if text.contains("did not answer")), "{:?}", silent.problem);
    }

    // With nix no longer a non-bypassable requirement, every refusal offers --skip-doctor the same
    // way: there is no per-kind epilogue left.
    #[test]
    fn every_refusal_offers_skip_doctor() {
        let run = drive_gate(READINESS_MAX_ATTEMPTS, |_| {
            vec![Check::fail("seller key", "key missing", "generate the key")]
        });
        assert_eq!(run.result, Err(()));
        assert!(run.err.contains("REFUSING to start"), "{}", run.err);
        assert!(run.err.contains("pass --skip-doctor"), "{}", run.err);
        assert!(
            !run.err.contains("not bypassable") && !run.err.contains("#745"),
            "{}",
            run.err
        );
    }
}
