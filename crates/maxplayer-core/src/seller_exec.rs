//! Agent-run + delivery-shaping helpers, neutral to any single seller lifecycle.
//!
//! Running the awarded agent (ACP driver), composing its delivery-instruction prompt, deriving the
//! delivery discriminator, and shaping the PUBLIC seller-claimed exec-metadata block are the same on
//! the legacy in-memory daemon and the durable node. This module owns them so neither lifecycle
//! depends on the other's error type: the helpers raise a neutral [`ExecError`] that each consumer
//! maps into its own (`DaemonError`, `NodeError`, …) — the same decoupling pattern as
//! [`crate::relay_auth`].

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[cfg(feature = "acp")]
use sha2::{Digest, Sha256};

use crate::driver::UsageMetadata;
use crate::gateway::TagSpec;
use crate::home::MaxplayerHome;
use crate::seller_git::DeliveryAgentIdentity;

/// A neutral agent-run / delivery-shaping failure. Distinct from any consumer's error type so no
/// lifecycle's error leaks here; callers map it into their own (`DaemonError`, `NodeError`, …).
#[derive(Debug, Clone)]
pub enum ExecError {
    /// Misconfiguration surfaced before the run (e.g. empty agent command).
    Config(String),
    /// The agent process failed, timed out, or ended non-terminal.
    Agent(String),
    /// The deadline-derived unified job timer expired. This says nothing about harness health.
    DeadlineExceeded,
    /// A harness SELF-PROBE's ACP idle timer expired: the agent process was started and sent
    /// request `request_id`, then produced no response and no stream update for `idle`.
    ///
    /// Typed apart from [`Self::Agent`] because the pre-advertise gate must tell it from a launcher
    /// that refused to run at all. It is still a health failure for the roster (a probe that cannot
    /// answer inside its own limit fails the probe), but it is a TIMING failure — a slow or
    /// unreachable model provider looks exactly like this — so the gate retries it instead of
    /// refusing to advertise on one silent turn and telling the operator to fix the launcher.
    ProbeIdle { request_id: u64, idle: Duration },
    /// A delivery-shaping policy refusal (e.g. an un-typeable delivery oid).
    Policy(String),
    /// The binary was built without the `acp` feature, so no agent can run.
    AcpRequired,
}

impl std::fmt::Display for ExecError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Config(message) => write!(f, "seller config: {message}"),
            Self::Agent(message) => write!(f, "seller agent error: {message}"),
            Self::DeadlineExceeded => {
                write!(f, "job deadline reached while the agent was still running")
            }
            Self::ProbeIdle { request_id, idle } => write!(
                f,
                "seller agent error: ACP request {request_id} timed out waiting for response \
                 (no response or update for {}s during a harness self-probe)",
                idle.as_secs()
            ),
            Self::Policy(message) => write!(f, "seller policy: {message}"),
            Self::AcpRequired => write!(
                f,
                "seller agent-run requires rebuilding with the acp feature: \
                 cargo run -p maxplayer --features acp -- seller serve"
            ),
        }
    }
}

impl std::error::Error for ExecError {}

/// A capability probe could not be MEASURED — as distinct from a probe that ran and found the binary
/// absent (#784).
///
/// The two must never be conflated. An absent binary is the ordinary "this seat cannot do that" and
/// simply omits the token; an unmeasurable probe means boot has no honest answer for that token and
/// must fail LOUDLY rather than silently publish a shorter capability set. A buyer commits sats on
/// this field, so "we could not check" is not allowed to look like "checked, and no".
#[derive(Debug)]
pub enum ProbeRunError {
    /// The probe argv was empty, so there was no command to run and nothing was measured.
    ///
    /// An argv this code failed to BUILD says nothing about the seat's environment. Reporting it as
    /// "not proven" would answer the capability question from a defect in the caller.
    EmptyArgv,
    /// The launcher process could not be spawned. Only raised under an executor whose launcher is a
    /// separate program from the probe target (docker): a missing `docker` means the probe never ran.
    /// Under a pass-through policy the probe program IS the target, so its absence is a clean "not
    /// proven", not this error.
    LauncherUnspawnable(std::io::Error),
    /// A pass-through probe target could not be spawned for a reason that does NOT establish the
    /// target is missing — resource exhaustion, an I/O failure, a target that exists but is not
    /// executable.
    ///
    /// See [`spawn_error_proves_absence`] for why only `NotFound` is allowed to mean "absent", and
    /// why `PermissionDenied` in particular is not.
    TargetUnspawnable(std::io::Error),
    /// The probe workdir was not a usable directory when the spawn failed, so the failure describes
    /// the WORKDIR and not the probe target.
    ///
    /// ⚠ This variant is why [`spawn_error_proves_absence`] is not the whole guard. Measured on this
    /// host: a target that resolves fine, spawned with a `current_dir` that does not exist, fails
    /// with `NotFound` — the SAME kind as a genuinely missing binary. Without this check the one kind
    /// we trust to mean "absent" would silently shorten the capability set whenever the probe workdir
    /// went missing, which is the exact defect this error type exists to prevent.
    WorkdirUnusable { path: PathBuf },
    /// The probe process was killed by a SIGNAL, so it never reported an exit status of its own.
    ///
    /// An OOM-killed `cargo` is the motivating case. The process was terminated by the environment
    /// rather than by finishing, so its non-success says nothing about whether the tool is installed.
    KilledBySignal { signal: i32 },
    /// The probe was still running at its wall-clock deadline and was killed. On the pre-advertise
    /// path an unbounded probe (a stuck `--version`, a docker pull with no registry answer) would
    /// hang the seller before it ever serves, so a timeout is a hard failure, not a "no".
    TimedOut { after: Duration },
    /// Waiting on the probe process itself failed, so its outcome is unknown.
    Wait(std::io::Error),
    /// The container RUNTIME failed, so the probe target never ran. Docker reports this as exit
    /// [`DOCKER_CLI_FAILURE`], which it uses for its own failures — an unreachable daemon, a missing
    /// or unpullable image, a name collision with a container that outlived an earlier probe — and
    /// NOT for anything the command inside the container did.
    ///
    /// That distinction is the whole reason this variant exists. Every one of those says "we could
    /// not check", and every one of them was previously indistinguishable from `cargo` being absent
    /// from the image.
    RuntimeFailure { code: i32 },
    /// The probe ran, but its container could not be removed afterwards.
    ///
    /// ⚠ THIS FAILS A PROBE THAT OTHERWISE SUCCEEDED, deliberately. The container name is
    /// deterministic per workdir, so residue does not sit still: the NEXT token's run collides with
    /// the survivor and docker refuses it with [`DOCKER_CLI_FAILURE`]. Reporting `Ok(true)` here and
    /// moving on would prove one token and then silently lose every token after it — and the loss
    /// would look exactly like a seat that genuinely has no python and no rust.
    CleanupFailed { container: String, detail: String },
}

/// Docker's exit status for a failure of the CLI itself rather than of the containerized command.
///
/// Documented by docker: `docker run` exits 125 when the run cannot be started at all, 126 when the
/// command is found but not executable, and 127 when it is not found. Only the last two describe the
/// probe target, so only those two can honestly answer the capability question.
const DOCKER_CLI_FAILURE: i32 = 125;

impl std::fmt::Display for ProbeRunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EmptyArgv => write!(
                f,
                "capability probe had an empty command, so nothing was measured — this is a defect \
                 in the probe definition, NOT evidence the capability is absent"
            ),
            Self::LauncherUnspawnable(error) => {
                write!(f, "capability probe launcher could not be spawned: {error}")
            }
            Self::TargetUnspawnable(error) => write!(
                f,
                "capability probe target could not be spawned ({error}) — this does not establish \
                 that the tool is missing, so the probe is unmeasured rather than negative"
            ),
            Self::WorkdirUnusable { path } => write!(
                f,
                "capability probe workdir {} was not a usable directory, so the spawn failure \
                 describes the workdir and not the probe target — the capability is unmeasured",
                path.display()
            ),
            Self::KilledBySignal { signal } => write!(
                f,
                "capability probe was killed by signal {signal} before it could report — an \
                 environment kill (OOM, for one) is NOT evidence the capability is absent"
            ),
            Self::TimedOut { after } => write!(
                f,
                "capability probe exceeded its {}s bound and was killed",
                after.as_secs()
            ),
            Self::Wait(error) => write!(f, "capability probe could not be waited on: {error}"),
            Self::RuntimeFailure { code } => write!(
                f,
                "capability probe container runtime failed (docker exit {code}) — the probe target \
                 never ran, so this is NOT evidence the capability is absent: check the docker \
                 daemon, the image, and for a container left by an earlier probe"
            ),
            Self::CleanupFailed { container, detail } => write!(
                f,
                "capability probe ran but its container {container} could not be removed ({detail}) \
                 — the next token's run would collide with the survivor and report absent, so the \
                 probe is failed here rather than after it has silently shortened the set"
            ),
        }
    }
}

impl std::error::Error for ProbeRunError {}

/// What supplied the ACP response timer for an agent run.
///
/// Both real jobs and self-probes use the same ACP driver, but only the former inherits its timer
/// from the job deadline. Keeping the source typed lets a real job expiry bypass harness strikes
/// while a probe that cannot answer inside its own health-check limit still fails the probe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentRunTimeout {
    /// A real job: the window still remaining, AND the absolute unix second it ends at.
    ///
    /// **Both, deliberately.** The remaining window is what the run is bounded by; the absolute
    /// deadline is what any durable artefact of the run — notably a container's cleanup stamp — must
    /// be derived from. Reconstructing the second from the first at some later instant (#996 F3)
    /// makes it a function of whatever the wall clock said then, which is exactly the property a
    /// deadline must not have.
    JobDeadline {
        remaining: Duration,
        deadline_unix: u64,
    },
    /// A harness probe, which has no job and therefore no job deadline — only its own limit.
    HarnessProbe(Duration),
}

impl AgentRunTimeout {
    #[cfg(feature = "acp")]
    fn duration(self) -> Duration {
        match self {
            Self::JobDeadline { remaining, .. } | Self::HarnessProbe(remaining) => remaining,
        }
    }

    /// The absolute deadline this run is bounded by, when it is a job's.
    ///
    /// `None` for a harness probe: there is no job deadline to carry, and inventing one from the
    /// probe's limit would be the same reconstruction this exists to avoid.
    #[cfg(feature = "acp")]
    fn deadline_unix(self) -> Option<u64> {
        match self {
            Self::JobDeadline { deadline_unix, .. } => Some(deadline_unix),
            Self::HarnessProbe(_) => None,
        }
    }
}

/// The in-container mount point for the per-job workdir under `docker` mode. The agent works here
/// (its ACP session cwd), the host workdir is bind-mounted here read-write, and NOTHING ELSE of the
/// host is mounted — so `$MAXPLAYER_HOME` (wallet/keys/journal) is absent from the container by
/// construction. Public because the container-side delivery orchestrator names the same path in the
/// inputs it hands the container (`delivery_orchestrator`), and one definition keeps the two equal.
pub const CONTAINER_WORKDIR: &str = "/work";

/// How the awarded agent command is launched. Pass-through and launcher runs stay on the host; a
/// docker run puts the command inside a container that mounts only the per-job workdir. The launch
/// is a pure transform over `(agent_command, JobLaunch)`, so the run/exec path stays executor-
/// agnostic — swapping executors is the only thing that changes here.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SandboxPolicy {
    kind: PolicyKind,
    /// Host ChatGPT auth for a Docker `codex-acp` command. All other commands ignore this value.
    codex_chatgpt: Option<crate::home::CodexChatgptConfig>,
    codex_session: Option<crate::home::CodexSessionSettings>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
enum PolicyKind {
    /// Spawn the agent command exactly as configured, on the host.
    #[default]
    Passthrough,
    /// Prepend a launcher argv (e.g. `bwrap …`) the command runs under, on the host.
    Launcher(Vec<String>),
    /// Run the command inside a container that mounts only the per-job workdir.
    Docker(DockerPolicy),
}

/// The default `docker` sandbox image a seat runs jobs in when `[sandbox] image` is unset. The
/// binary OWNS this ref: it pins the version to this build's `CARGO_PKG_VERSION`, so a seller who
/// installs the npm package and does nothing gets the sandbox image published for exactly that
/// release (`.github/workflows/publish-sandbox-image.yml` pushes `:v<release-tag>`, matching this
/// crate's version). The `[sandbox] image` config field remains ONLY for a future fully-custom
/// image — it is deliberately NOT a version selector; sellers never pin a version by hand.
pub const DEFAULT_SANDBOX_IMAGE: &str =
    concat!("ghcr.io/makeprisms/maxplayer-sandbox:v", env!("CARGO_PKG_VERSION"));

/// A resolved `docker` executor: a validated image, plus any operator-named extra environment to
/// carry in. Built from [`crate::home::SandboxConfig`] via [`SandboxPolicy::from_config`], which
/// defaults the image to [`DEFAULT_SANDBOX_IMAGE`] when the operator names none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DockerPolicy {
    image: String,
    forward_env: Vec<String>,
    /// The container runtime (`docker run --runtime <name>`), `None` ⇒ the daemon default (`runc`).
    /// The v1 posture sets this to `runsc` (gVisor) on Linux, where it is the primary boundary; a Mac
    /// seat leaves it unset and leans on the platform VM plus the hardening flags. Resolved from
    /// [`crate::home::SandboxConfig::runtime`].
    runtime: Option<String>,
    /// The dedicated docker network the container joins (`docker run --network <name>`), `None` ⇒
    /// the daemon default bridge. Resolved from [`crate::home::SandboxConfig::network`]. The network
    /// is what gives the #797 egress rules a stable interface to scope to — see
    /// [`crate::sandbox_net`].
    network: Option<String>,
    /// The port range the per-job credential proxy binds inside, `None` ⇒ the shipped ephemeral-port
    /// behaviour. Resolved from [`crate::home::SandboxConfig::proxy_port_range`]. Carried on the
    /// policy because the proxy is started by the same launch path that builds the argv, and the
    /// firewall pinhole and the bind must name the same ports or the job cannot reach its model.
    proxy_ports: Option<crate::sandbox_net::PortRange>,
    /// Credentials the proxy sources from a host FILE instead of the daemon's environment (#852).
    /// Resolved from [`crate::home::SandboxConfig::file_credentials`]. Carried on the policy for the
    /// same reason as `proxy_ports`: the containment path that reads them is the one that builds the
    /// launch, so both come from one config value rather than being written down twice.
    file_credentials: Vec<crate::home::FileCredential>,
    /// Vendor-hosted MCP servers offered through the proxy — the Proxy swap route. Resolved from
    /// [`crate::home::SandboxConfig::mcp_tools`]. Carried on the policy for the same reason as
    /// `file_credentials`: the containment path that mints their placeholders is the launch path.
    mcp_tools: Vec<crate::home::McpToolConfig>,
    /// Operator-named resolver addresses for contained jobs, from
    /// [`crate::home::SandboxConfig::dns_servers`], **canonicalised and de-duplicated** by
    /// [`crate::sandbox_dns::from_config`] — the same function every launch resolves through. Empty
    /// ⇒ nothing usable was configured, so each launch discovers the host's own upstreams.
    ///
    /// Canonical rather than raw so that anything reading the policy describes the plan launches
    /// actually install: two spellings of one address are one resolver and one pair of rules, and a
    /// blank entry is not a resolver at all. Carried on the policy for the same reason as
    /// `proxy_ports`: the argv that mounts the job's `resolv.conf` and the policy that opens port 53
    /// to those addresses must name the same resolvers, or the job is handed a resolver its own
    /// firewall drops.
    dns_servers: Vec<String>,
    /// Container-side delivery (Track B), `None` ⇒ the host delivery path. Resolved from
    /// [`crate::home::SandboxConfig::container_delivery`] and its two companion keys. Carried on the
    /// policy so the one `[sandbox]` parse decides both the executor and where git runs.
    container_delivery: Option<ContainerDeliveryPolicy>,
}

/// The default `[sandbox] container_delivery_token_cap_secs`: 6 hours, the relay brief's default
/// `SCOPED_TOKEN_MAX_LIFETIME` (`docs/superpowers/briefs/2026-08-31-relay-scoped-token-lifetime.md`).
pub const DEFAULT_CONTAINER_DELIVERY_TOKEN_CAP_SECS: u64 = 21_600;

/// The resolved container-side delivery settings of a docker seat that delivers from inside the
/// container — the default for `mode = "docker"`. Absent from a seat on the host delivery path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContainerDeliveryPolicy {
    /// How the container obtains its branch-scoped push token.
    pub token: crate::home::ContainerDeliveryToken,
    /// The relay's cap on a long-lived scoped token's lifetime, in seconds. The host refuses to mint a
    /// long-lived token that would outlive it.
    pub token_cap_secs: u64,
}

/// The agent-auth environment carried from the daemon into the container.
///
/// A host executor inherits the daemon's environment, so a signed-in CLI simply works; a container
/// inherits NOTHING, and without this every docker job dies on an auth error the operator can only
/// fix by baking a credential into an image layer. Forwarding at run time keeps the secret out of a
/// distributable artifact and lets it be rotated by restarting the daemon.
///
/// An ALLOWLIST, never the whole environment: the container runs a stranger's code, so it receives
/// the named variables and nothing else. The names come from the auth prerequisites the presets
/// already state (`agent_presets::preset_prerequisite`) — nothing here is invented, and a preset
/// whose CLI reads something else is served by `[sandbox] forward_env`.
///
/// The base-URL pair rides along deliberately. An operator who points the daemon at a gateway and
/// gets the key forwarded WITHOUT the endpoint would have the credential sent to the default
/// provider instead — a worse failure than not forwarding at all.
pub const FORWARDED_AGENT_ENV: &[&str] = &[
    // claude — `preset_prerequisite("claude")` names ANTHROPIC_API_KEY; the OAuth pair is what
    // `claude /login` actually leaves behind.
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "ANTHROPIC_BASE_URL",
    // codex — `preset_prerequisite("codex")` names OPENAI_API_KEY.
    "OPENAI_API_KEY",
    "OPENAI_BASE_URL",
];

/// The per-job facts a launch needs beyond the agent command: where the job's workdir is on the
/// host (the docker bind-mount source), the delivery-identity env to carry into the run, and the
/// host uid/gid to run the container as (so bind-mounted output is owned by the seller and the
/// snapshot can read it).
pub struct JobLaunch<'a> {
    pub workdir: &'a Path,
    pub env: &'a [(String, String)],
    pub uid: u32,
    pub gid: u32,
    /// The name of the holder container whose network namespace this job joins, when egress
    /// containment has been established for it (#797, [`crate::sandbox_netns`]). `None` ⇒ the job gets
    /// the configured network, i.e. the behaviour before containment existed.
    ///
    /// This is the difference between "a network was configured" and "the policy is in force": the
    /// rules live in the namespace this names, and they were installed before this job's process
    /// existed. A `Some` here is therefore a containment claim, not a networking preference.
    pub netns: Option<&'a str>,
    /// The MCP servers this launch attaches to the agent's session (the Proxy swap vendor tools,
    /// [`PreparedLaunch::mcp_servers`]). The argv builder reads them for ONE fact: whether any of
    /// them names the proxy's docker alias, which is what decides the `--add-host` pinhole for an
    /// uncontained job. Empty for a launch with no vendor tool, and for every probe.
    pub mcp_servers: &'a [crate::driver::McpServer],
    /// A host file to bind-mount read-only at `/etc/resolv.conf`, when this job needs a resolver
    /// docker will not give it. `None` ⇒ the container keeps whatever the daemon wrote.
    ///
    /// Present for gVisor jobs and measured, not assumed: docker's embedded resolver at
    /// `127.0.0.11` never answers inside a runsc sandbox, and `--dns` does not change what the
    /// daemon writes on a user-defined network, so the file is the only lever that reaches the job.
    pub resolv_conf: Option<&'a Path>,
}

/// One bind or volume mount a docker launch adds after the workdir mount.
///
/// Two shapes because the two things a job may be handed live in different places. The
/// container-delivery exchange directory is a HOST directory ([`Self::Bind`]). A held tool's per-job
/// socket lives inside the holder's runtime VOLUME, in a directory the holder created after it
/// started ([`Self::VolumeSubpath`]) — a bind mount cannot reach it, and mounting the whole volume
/// would hand a job every other job's socket. `volume-subpath` needs Docker Engine 26 or newer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExtraMount {
    /// A verified input cache; the job may read but never alter the host baseline.
    ReadOnlyBind { host: PathBuf, container: String },
    /// `-v <host>:<container>`, read-write.
    Bind { host: PathBuf, container: String },
    /// `--mount type=volume,src=<volume>,dst=<container>,volume-subpath=<subpath>`, read-write.
    VolumeSubpath { volume: String, subpath: String, container: String },
}

impl ExtraMount {
    /// The docker argv fragment for this mount.
    pub fn argv(&self) -> Vec<String> {
        match self {
            Self::ReadOnlyBind { host, container } => vec!["-v".into(), format!("{}:{container}:ro", host.display())],
            Self::Bind { host, container } => {
                vec!["-v".into(), format!("{}:{container}", host.display())]
            }
            Self::VolumeSubpath { volume, subpath, container } => vec![
                "--mount".into(),
                format!("type=volume,src={volume},dst={container},volume-subpath={subpath}"),
            ],
        }
    }
}

/// What a caller attaches to one job beyond the agent command: MCP servers for the agent's
/// session, and mounts for the job container. Empty for a job with no tool; the Holder route fills
/// both (its socket mount and its bridge entry), the container-delivery orchestrator fills only the
/// servers (the host already mounted its container).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JobAttachments {
    pub mcp_servers: Vec<crate::driver::McpServer>,
    pub extra_mounts: Vec<ExtraMount>,
}

impl JobAttachments {
    /// The union of several attachments, in order: several held tools give a job several sockets
    /// and several server entries, and the launch takes them as one list.
    pub fn merge(parts: impl IntoIterator<Item = JobAttachments>) -> Self {
        let mut merged = Self::default();
        for part in parts {
            merged.mcp_servers.extend(part.mcp_servers);
            merged.extra_mounts.extend(part.extra_mounts);
        }
        merged
    }
}

/// What the ACP driver spawns: the process `program` + `args`, and the `cwd` the ACP session runs
/// in. `cwd` is the host workdir for a host launch, and the in-container mount point for a docker
/// launch (the host path does not exist inside the container).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentLaunch {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
}

impl SandboxPolicy {
    /// Internal container handoff: settings are typed and travel outside the agent environment.
    pub(crate) fn with_codex_session(
        mut self,
        settings: Option<crate::home::CodexSessionSettings>,
    ) -> Self {
        self.codex_session = settings;
        self
    }

    fn codex_session_for_command(
        &self,
        argv: &[String],
    ) -> Option<crate::home::CodexSessionSettings> {
        let name = argv
            .first()
            .and_then(|p| Path::new(p).file_name())
            .and_then(|s| s.to_str());
        (name == Some("codex-acp"))
            .then(|| self.codex_session.clone())
            .flatten()
    }

    /// A pass-through policy: the agent command runs exactly as configured.
    pub fn passthrough() -> Self {
        Self {
            kind: PolicyKind::Passthrough,
            codex_chatgpt: None,
            codex_session: None,
        }
    }

    /// A policy that runs the agent command inside `launcher` (its argv is prepended). An empty
    /// launcher is a pass-through.
    pub fn wrapped(launcher: Vec<String>) -> Self {
        let kind = if launcher.is_empty() {
            PolicyKind::Passthrough
        } else {
            PolicyKind::Launcher(launcher)
        };
        Self {
            kind,
            codex_chatgpt: None,
            codex_session: None,
        }
    }

    /// A policy that runs the agent command inside a container.
    pub fn docker(policy: DockerPolicy) -> Self {
        Self {
            kind: PolicyKind::Docker(policy),
            codex_chatgpt: None,
            codex_session: None,
        }
    }

    /// Resolve the policy from the optional `[sandbox]` config. Absent ⇒ pass-through. Under docker
    /// mode a missing (or blank) `image` DEFAULTS to [`DEFAULT_SANDBOX_IMAGE`] — the binary supplies
    /// the version-pinned GHCR ref — so a fresh seller who sets only `mode = "docker"` gets a working
    /// container without naming an image.
    ///
    /// The container-delivery default depends on the uid the container will run as
    /// ([`job_identity`]): see [`Self::from_config_as`].
    pub fn from_config(config: Option<&crate::home::SandboxConfig>) -> Result<Self, ExecError> {
        Self::from_config_as(config, job_identity().0)
    }

    /// [`Self::from_config`] for a container that will run as `container_uid` — the uid `docker run
    /// --user` gets, which is this daemon's own ([`job_identity`]). Injected so the resolution is
    /// testable for a root seat without being one.
    ///
    /// Under uid 0 the job is root INSIDE the container, and the same-uid boundary between the job
    /// and the delivery orchestrator is at its weakest, so container delivery is NOT the default for
    /// such a seat: an absent `container_delivery` resolves to the host path there, and only an
    /// explicit `container_delivery = true` selects the container
    /// ([`crate::home::SandboxConfig::container_delivery_enabled`]).
    pub fn from_config_as(
        config: Option<&crate::home::SandboxConfig>,
        container_uid: u32,
    ) -> Result<Self, ExecError> {
        use crate::home::SandboxMode;
        let Some(config) = config else {
            return Ok(Self::passthrough());
        };
        if config.harnesses.codex.is_some() && config.mode != SandboxMode::Docker {
            return Err(ExecError::Config(
                "[sandbox.harnesses.codex] requires sandbox mode = docker".into(),
            ));
        }
        match config.mode {
            SandboxMode::Launcher => {
                // The container-delivery keys name a container that launcher mode never creates. A
                // seat that sets them under `launcher` has a config that says two different things
                // about where git runs, so it is refused here rather than read as "host path".
                //
                // `container_delivery = false` is the ONE exception, and it is not a courtesy: since
                // the docker default moved to the container path, that value is how an operator
                // writes down "the host path". Under launcher mode it names the path the mode already
                // takes, so it contradicts nothing and refusing it would refuse a true statement.
                // The ABSENT key is the same case, and it is every launcher seat: the flipped default
                // must never make one of them refuse to boot.
                if config.container_delivery == Some(true)
                    || config.container_delivery_token.is_some()
                    || config.container_delivery_token_cap_secs.is_some()
                {
                    return Err(ExecError::Config(
                        "[sandbox] container_delivery = true, container_delivery_token and \
                         container_delivery_token_cap_secs require mode = \"docker\", because \
                         launcher mode creates no container to run the git steps in \
                         (container_delivery = false is accepted: it names the path launcher mode \
                         already takes)"
                            .into(),
                    ));
                }
                // The tool tables name a container that launcher mode never creates: the Proxy swap
                // route hands the session an MCP entry the launcher path never builds, and the
                // Holder route mounts a socket directory into a container. A seat that declares a
                // tool under `launcher` would start holders at boot and then run every job without
                // them, silently. Refused instead.
                if !config.mcp_tools.is_empty() || !config.held_tools.is_empty() {
                    return Err(ExecError::Config(
                        "[sandbox] mcp_tools and held_tools require mode = \"docker\": launcher mode \
                         creates no container to hand a tool to, so a tool declared here would be \
                         accepted and then never reach a job"
                            .into(),
                    ));
                }
                Ok(Self::wrapped(config.launcher.clone()))
            }
            SandboxMode::Docker => {
                let image = config
                    .image
                    .clone()
                    .filter(|image| !image.trim().is_empty())
                    .unwrap_or_else(|| DEFAULT_SANDBOX_IMAGE.to_string());
                // Trimmed ONCE here, so `--runtime` gets the same name the §5.6 runsc gate
                // (`session::seat_runs_runsc`, which trims) keyed on: `" runsc "` is runsc for both.
                let runtime = config
                    .runtime
                    .as_deref()
                    .map(str::trim)
                    .filter(|runtime| !runtime.is_empty())
                    .map(str::to_owned);
                let network = config
                    .network
                    .clone()
                    .filter(|network| !network.trim().is_empty());
                // A malformed range is refused HERE, at config resolution, not at job time. The
                // alternative — falling back to an ephemeral port — would silently move the proxy
                // outside the range the firewall pinhole names, and the seat would look contained
                // while every job failed to reach its model for a reason no message explains.
                let proxy_ports = config
                    .proxy_port_range
                    .as_deref()
                    .map(str::trim)
                    .filter(|range| !range.is_empty())
                    .map(crate::sandbox_net::PortRange::parse)
                    .transpose()
                    .map_err(|error| {
                        ExecError::Config(format!("[sandbox] proxy_port_range: {error}"))
                    })?;
                // Validated HERE, at config resolution, for the same reason as the port range: a
                // resolver that is a hostname or a loopback stub cannot serve a sandboxed job, and
                // discovering that at job time would fail every job with an error that names the
                // symptom rather than the config key.
                //
                // The CANONICAL addresses are what the policy carries, not the raw config vector.
                // `sandbox_dns::from_config` trims, drops blanks, canonicalises each address and
                // de-duplicates, and every launch resolves through it — so a policy holding the raw
                // list would describe a different plan from the one launches install: `["1.1.1.1",
                // "1.1.1.1"]` claims four port-53 rules where two are rendered, and `[" "]` claims a
                // named resolver where a launch performs host discovery. Anything reading the policy
                // (`doctor` above all) then reports numbers no job will ever have.
                let configured_resolvers = crate::sandbox_dns::from_config(&config.dns_servers)
                    .map_err(|error| ExecError::Config(error.to_string()))?
                    .map(|resolvers| resolvers.addresses().to_vec())
                    .unwrap_or_default();
                if let Some(codex) = &config.codex_chatgpt {
                    if !codex.auth_file.is_absolute() {
                        return Err(ExecError::Config(format!(
                            "[sandbox] codex_chatgpt: auth_file must be absolute, got {}",
                            codex.auth_file.display()
                        )));
                    }
                }
                // Refused HERE, at config resolution, for the same reason as a malformed port range:
                // a relative path would otherwise resolve against whatever cwd the daemon happens to
                // have, and the job would fail to authenticate with nothing naming the path as the
                // cause.
                for cred in &config.file_credentials {
                    if !cred.path.is_absolute() {
                        return Err(ExecError::Config(format!(
                            "[sandbox] file_credentials: path must be absolute, got {}",
                            cred.path.display()
                        )));
                    }
                    for (label, value) in [
                        ("field", &cred.field),
                        ("env", &cred.env),
                        ("upstream", &cred.upstream),
                    ] {
                        if value.trim().is_empty() {
                            return Err(ExecError::Config(format!(
                                "[sandbox] file_credentials: {label} must not be empty (path {})",
                                cred.path.display()
                            )));
                        }
                    }
                    // Checked here as well as in the deserializer because `FileCredential` is also
                    // constructed in code, which never goes through serde. An empty list would leave
                    // the client talking to the vendor with the placeholder.
                    if cred.endpoint_args.is_empty() {
                        return Err(ExecError::Config(format!(
                            "[sandbox] file_credentials: endpoint_args must name at least one flag \
                             (path {})",
                            cred.path.display()
                        )));
                    }
                    for flag in &cred.endpoint_args {
                        if flag.trim().is_empty() {
                            return Err(ExecError::Config(format!(
                                "[sandbox] file_credentials: endpoint_args must not contain an empty \
                                 flag (path {})",
                                cred.path.display()
                            )));
                        }
                        // The same no-whitespace invariant the deserializer enforces. Repeated here
                        // because a code-constructed `FileCredential` never passes through serde, so
                        // the deserializer's guard is not a guard over this path.
                        if flag.chars().any(char::is_whitespace) {
                            return Err(ExecError::Config(format!(
                                "[sandbox] file_credentials: endpoint_args flag {flag:?} contains \
                                 whitespace; give one flag per entry, unpadded (path {})",
                                cred.path.display()
                            )));
                        }
                    }
                    if crate::credential_proxy::authority_of(&cred.upstream).is_none() {
                        return Err(ExecError::Config(format!(
                            "[sandbox] file_credentials: upstream {} is not a valid URL",
                            cred.upstream
                        )));
                    }
                    // Forwarding the SAME variable the placeholder occupies is refused rather than
                    // merged. Both would reach the launch as `-e NAME=…` and only one can win, so the
                    // seat's behaviour would rest on argument order; and if the daemon's copy differs
                    // from the file's (a stale export beside a re-logged-in file) it is not in the
                    // substitution set and would cross RAW. A config error is the only outcome here
                    // that cannot leak.
                    let env_name = cred.env.trim();
                    if config.forward_env.iter().any(|name| name.trim() == env_name)
                        || FORWARDED_AGENT_ENV.contains(&env_name)
                    {
                        return Err(ExecError::Config(format!(
                            "[sandbox] file_credentials: {env_name} is also forwarded as an \
                             environment variable — remove it from forward_env, because the \
                             placeholder and the daemon's own copy cannot both occupy it"
                        )));
                    }
                    // And the same name claimed by two entries. Docker keeps the LAST `-e NAME=…`,
                    // so the shadowed entry's placeholder never reaches the container and its
                    // upstream rejects every job — a per-job failure nobody can attribute to a
                    // config typo. Neither value is real, so this is fail-visible rather than a
                    // leak; it is refused here because boot is where the operator is still looking.
                    if config
                        .file_credentials
                        .iter()
                        .filter(|other| other.env.trim() == env_name)
                        .count()
                        > 1
                    {
                        return Err(ExecError::Config(format!(
                            "[sandbox] file_credentials: {env_name} is claimed by two entries — \
                             docker keeps the last one, so the other's placeholder never reaches \
                             the container and its upstream rejects every job"
                        )));
                    }
                }
                // Proxied vendor MCP tools (the Proxy swap route), refused HERE for the same reasons
                // as a file credential: a relative path, a URL the proxy cannot route, or a name the
                // agent cannot address would otherwise surface as a per-job failure with nothing
                // naming the config line.
                for tool in &config.mcp_tools {
                    let name = tool.name.trim();
                    if name.is_empty()
                        || !name
                            .chars()
                            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
                    {
                        return Err(ExecError::Config(format!(
                            "[sandbox] mcp_tools: name {:?} must be non-empty and use only ASCII \
                             letters, digits, `_` and `-` (url {})",
                            tool.name, tool.url
                        )));
                    }
                    if config
                        .mcp_tools
                        .iter()
                        .filter(|other| other.name.trim() == name)
                        .count()
                        > 1
                    {
                        return Err(ExecError::Config(format!(
                            "[sandbox] mcp_tools: name {name} is claimed by two entries — the agent \
                             addresses tools by server name, so only one can be reached"
                        )));
                    }
                    if let Err(why) = split_mcp_url(&tool.url) {
                        return Err(ExecError::Config(format!(
                            "[sandbox] mcp_tools: url {} {why} (tool {name})",
                            tool.url
                        )));
                    }
                    if !tool.credential.path.is_absolute() {
                        return Err(ExecError::Config(format!(
                            "[sandbox] mcp_tools: credential.path must be absolute, got {} (tool {name})",
                            tool.credential.path.display()
                        )));
                    }
                    if tool.credential.field.trim().is_empty() {
                        return Err(ExecError::Config(format!(
                            "[sandbox] mcp_tools: credential.field must not be empty (tool {name})"
                        )));
                    }
                }
                // Held tools (the Holder route). Refused HERE, so a seat that cannot address its tools
                // does not boot and then fail every job: the server name is what the agent addresses
                // AND what names the holder container and the job's socket directory, so it must be
                // plain and unique — across held tools and across the proxied MCP tools, which share
                // the session's server list.
                for tool in &config.held_tools {
                    let name = tool.server_name.trim();
                    if name.is_empty()
                        || !name
                            .chars()
                            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
                    {
                        return Err(ExecError::Config(format!(
                            "[sandbox] held_tools: server_name {:?} must be non-empty and use only ASCII \
                             letters, digits, `_` and `-` (image {})",
                            tool.server_name, tool.image
                        )));
                    }
                    if config
                        .held_tools
                        .iter()
                        .filter(|other| other.server_name.trim() == name)
                        .count()
                        > 1
                    {
                        return Err(ExecError::Config(format!(
                            "[sandbox] held_tools: server_name {name} is claimed by two entries — the agent \
                             addresses tools by server name, so only one can be reached"
                        )));
                    }
                    if config.mcp_tools.iter().any(|mcp| mcp.name.trim() == name) {
                        return Err(ExecError::Config(format!(
                            "[sandbox] held_tools: server_name {name} is also a [[sandbox.mcp_tools]] name — \
                             both land on the job's session, so only one can be reached"
                        )));
                    }
                    if tool.image.trim().is_empty() {
                        return Err(ExecError::Config(format!(
                            "[sandbox] held_tools: image must not be empty (tool {name})"
                        )));
                    }
                    for (label, path) in [("config", &tool.config), ("credential_file", &tool.credential_file)] {
                        if !path.is_absolute() {
                            return Err(ExecError::Config(format!(
                                "[sandbox] held_tools: {label} must be absolute, got {} (tool {name})",
                                path.display()
                            )));
                        }
                    }
                }
                // A zero cap would refuse every long-lived mint; it is a typo, not a policy, and is
                // refused at config resolution so the seat does not fail its first job instead.
                if config.container_delivery_token_cap_secs == Some(0) {
                    return Err(ExecError::Config(
                        "[sandbox] container_delivery_token_cap_secs must be greater than zero".into(),
                    ));
                }
                // ON unless the operator wrote `container_delivery = false` — or the container
                // would run as root, where the absent key resolves to the host path instead.
                // `container_delivery_enabled` is the one place that reads the default, and the
                // seller boot line reports what it decided.
                let container_delivery = config.container_delivery_enabled(container_uid).then(|| {
                    ContainerDeliveryPolicy {
                        token: config.container_delivery_token.unwrap_or_default(),
                        token_cap_secs: config
                            .container_delivery_token_cap_secs
                            .unwrap_or(DEFAULT_CONTAINER_DELIVERY_TOKEN_CAP_SECS),
                    }
                });
                let mut policy = Self::docker(DockerPolicy {
                    image,
                    forward_env: config.forward_env.clone(),
                    runtime,
                    network,
                    proxy_ports,
                    file_credentials: config.file_credentials.clone(),
                    mcp_tools: config.mcp_tools.clone(),
                    dns_servers: configured_resolvers,
                    container_delivery,
                });
                policy.codex_chatgpt = config.codex_chatgpt.clone();
                policy.codex_session = config.harnesses.codex.clone();
                Ok(policy)
            }
        }
    }

    /// Whether this policy launches the command directly on the host with no wrapping.
    pub fn is_passthrough(&self) -> bool {
        matches!(self.kind, PolicyKind::Passthrough)
    }

    /// The launcher argv this policy prepends, empty under a pass-through or a docker policy. The
    /// seller boot gate's doctor check reads argv0 from here to verify the launcher resolves BEFORE
    /// it can break every job at spawn — the same argv [`Self::launch`] prepends, so the check tests
    /// exactly what the exec path runs. Under `docker` there is no launcher argv to resolve; the
    /// executor is named by [`Self::docker_image`] instead.
    pub fn launcher(&self) -> &[String] {
        match &self.kind {
            PolicyKind::Launcher(launcher) => launcher,
            PolicyKind::Passthrough | PolicyKind::Docker(_) => &[],
        }
    }

    /// The operator's extra `[sandbox] forward_env` names, `None` under a host policy — which needs
    /// no forwarding at all, having inherited the daemon's environment. The `None`/`Some(&[])`
    /// distinction is load-bearing: it separates "nothing to forward" from "forward the built-in
    /// set and nothing more".
    pub fn forward_env(&self) -> Option<&[String]> {
        match &self.kind {
            PolicyKind::Docker(policy) => Some(&policy.forward_env),
            PolicyKind::Passthrough | PolicyKind::Launcher(_) => None,
        }
    }

    /// The image a docker policy runs the command in, `None` under a host policy. The doctor checks
    /// read it to name the executor the seat is actually configured for: `launcher()` is empty under
    /// docker too, and reporting that as "no launcher" would read as "unsandboxed".
    pub fn docker_image(&self) -> Option<&str> {
        match &self.kind {
            PolicyKind::Docker(policy) => Some(policy.image.as_str()),
            PolicyKind::Passthrough | PolicyKind::Launcher(_) => None,
        }
    }

    /// The dedicated sandbox network a docker policy joins its containers to, `None` under a host
    /// policy or when the operator has not configured one.
    pub fn sandbox_network(&self) -> Option<&str> {
        match &self.kind {
            PolicyKind::Docker(policy) => policy.network.as_deref(),
            PolicyKind::Passthrough | PolicyKind::Launcher(_) => None,
        }
    }

    /// The port range the credential proxy must bind inside for this seat, `None` ⇒ an ephemeral
    /// port. Read by the containment path so the proxy's bind and the firewall's pinhole name the
    /// same ports — two artifacts that must agree, derived from one config value rather than
    /// written down twice.
    pub fn proxy_ports(&self) -> Option<crate::sandbox_net::PortRange> {
        match &self.kind {
            PolicyKind::Docker(policy) => policy.proxy_ports,
            PolicyKind::Passthrough | PolicyKind::Launcher(_) => None,
        }
    }

    /// The operator-named resolver addresses, empty when none were configured — which means
    /// "discover the host's own at launch", not "no resolver".
    ///
    /// Read by the containment path so the file a job is handed and the port-53 exceptions its
    /// policy opens come from one config value rather than being decided twice.
    pub fn dns_servers(&self) -> &[String] {
        match &self.kind {
            PolicyKind::Docker(policy) => &policy.dns_servers,
            PolicyKind::Passthrough | PolicyKind::Launcher(_) => &[],
        }
    }

    /// The file-sourced credentials this policy contains (#852), empty under a host policy — which
    /// needs no containment at all, having inherited the daemon's environment and filesystem.
    pub fn file_credentials(&self) -> &[crate::home::FileCredential] {
        match &self.kind {
            PolicyKind::Docker(policy) => &policy.file_credentials,
            PolicyKind::Passthrough | PolicyKind::Launcher(_) => &[],
        }
    }

    /// The vendor MCP servers this policy offers through the proxy (the Proxy swap route), empty
    /// under a host policy — there is no container to keep a credential out of, and no proxy.
    pub fn mcp_tools(&self) -> &[crate::home::McpToolConfig] {
        match &self.kind {
            PolicyKind::Docker(policy) => &policy.mcp_tools,
            PolicyKind::Passthrough | PolicyKind::Launcher(_) => &[],
        }
    }

    /// The host ChatGPT auth source for Docker Codex, absent for all other policy modes.
    pub fn codex_chatgpt(&self) -> Option<&crate::home::CodexChatgptConfig> {
        match &self.kind {
            PolicyKind::Docker(_) => self.codex_chatgpt.as_ref(),
            PolicyKind::Passthrough | PolicyKind::Launcher(_) => None,
        }
    }

    /// The container-side delivery settings, `Some` for a docker policy that delivers from inside
    /// the container — which is the DEFAULT for `mode = "docker"`. `None` ⇒ the host delivery path:
    /// a launcher or pass-through policy, or a docker seat with `[sandbox] container_delivery =
    /// false`.
    pub fn container_delivery(&self) -> Option<ContainerDeliveryPolicy> {
        match &self.kind {
            PolicyKind::Docker(policy) => policy.container_delivery,
            PolicyKind::Passthrough | PolicyKind::Launcher(_) => None,
        }
    }

    /// The host argv for `agent_command` under this policy — the command unchanged under
    /// pass-through, the launcher argv followed by the command under a launcher — or `None` under a
    /// docker policy, whose launch is not expressible as a bare host argv (it needs the per-job
    /// mount, uid and env; see [`Self::launch`]). The containment probe, which measures a policy
    /// with no job to launch, is the only caller.
    pub fn wrap(&self, agent_command: &[String]) -> Option<Vec<String>> {
        match &self.kind {
            PolicyKind::Passthrough => Some(agent_command.to_vec()),
            PolicyKind::Launcher(launcher) => {
                let mut argv = Vec::with_capacity(launcher.len() + agent_command.len());
                argv.extend_from_slice(launcher);
                argv.extend_from_slice(agent_command);
                Some(argv)
            }
            PolicyKind::Docker(_) => None,
        }
    }

    /// Build what the ACP driver spawns for `agent_command` under this policy and the per-job
    /// `job`. Fails closed when the agent command is empty (a wrapper alone is not a runnable
    /// command).
    pub fn launch(
        &self,
        agent_command: &[String],
        job: &JobLaunch<'_>,
    ) -> Result<AgentLaunch, ExecError> {
        self.launch_with_mounts(agent_command, job, &[])
    }

    /// [`Self::launch`] with extra read-write mounts for a docker launch ([`ExtraMount`]), added after
    /// the workdir mount. A host executor has no mount namespace to add to and ignores them. The
    /// container-delivery launch mounts its per-job exchange directory this way, and a held tool
    /// mounts the job's socket directory — so ONE argv builder still serves every launch, and the
    /// only difference between them is the command and this list.
    pub fn launch_with_mounts(
        &self,
        agent_command: &[String],
        job: &JobLaunch<'_>,
        extra_mounts: &[ExtraMount],
    ) -> Result<AgentLaunch, ExecError> {
        if agent_command.is_empty() {
            return Err(ExecError::Config("agent_command empty".into()));
        }
        let argv = match &self.kind {
            PolicyKind::Passthrough => agent_command.to_vec(),
            PolicyKind::Launcher(launcher) => {
                let mut argv = Vec::with_capacity(launcher.len() + agent_command.len());
                argv.extend_from_slice(launcher);
                argv.extend_from_slice(agent_command);
                argv
            }
            PolicyKind::Docker(policy) => {
                // A placeholder shares the container environment with the delivery identity, the
                // forwarded allowlist, and any base-URL override. Docker keeps the LAST
                // `-e NAME=…`, so a name set twice silences one claimant: its placeholder never
                // arrives and its upstream rejects every job. `contain_env_values` cannot cause
                // this — it resolves an override by mutating the pair it finds — so the appended
                // file-credential pairs are the only path that can produce a duplicate.
                //
                // Scoped to file-credential names deliberately. A seat with no `file_credentials`
                // iterates nothing here, so this guard cannot change any launch that works today.
                for cred in &policy.file_credentials {
                    let name = cred.env.trim();
                    if job.env.iter().filter(|(key, _)| key.trim() == name).count() > 1 {
                        return Err(ExecError::Config(format!(
                            "the container environment sets {name} twice — docker keeps the last \
                             value, so the placeholder for {} would be dropped and every job to \
                             it would fail to authenticate",
                            cred.upstream
                        )));
                    }
                }
                let argv = policy.run_argv(agent_command, job, extra_mounts);
                // The ACP session runs at the in-container mount point, not the host path.
                return Ok(split_argv(argv, PathBuf::from(CONTAINER_WORKDIR)));
            }
        };
        Ok(split_argv(argv, job.workdir.to_path_buf()))
    }
}

impl DockerPolicy {
    /// The `docker run …` argv that launches `agent_command` in the container. It mounts ONLY the
    /// per-job workdir (read-write, at [`CONTAINER_WORKDIR`]) so the host `$MAXPLAYER_HOME` is absent by
    /// construction, drops to the seller's uid/gid so the mounted output is owned by the seller,
    /// and carries the delivery-identity env. ACP stdio survives through
    /// `docker run -i` (stdin/stdout piped; no tty).
    ///
    /// Hardening, because the job is a stranger's code and the docker defaults are wrong for it:
    ///
    /// `--cap-drop ALL` — a non-root `--user` already leaves the process with an EMPTY effective
    /// capability set, so this removes no capability the job could use today. It pins the BOUNDING
    /// set to empty, so no capability can be regained (e.g. via a setuid-root binary), and states the
    /// zero-capability posture explicitly rather than leaning on the uid to imply it. Cheap and safe
    /// — dev toolchains (`npm`/`pip`/`cargo` installing under $HOME as the same uid) need no
    /// capability. Paired with `no-new-privileges` below, the two close the setuid → container-root
    /// route from both ends.
    ///
    /// `--security-opt no-new-privileges` — the setuid-root binaries a base image ships
    /// (`node:22-bookworm-slim` carries 8, `su`/`mount`/`umount` among them) are the other half.
    /// Without the flag `NoNewPrivs` is 0 and a job can try to become container-root; with it that
    /// route is closed. The host tree is unreachable either way — this narrows what a job can do
    /// inside its own container, not what it can reach outside.
    ///
    /// `--init` — otherwise PID 1 is the ACP adapter, a node process that does not reap. An agent that
    /// spawns subprocesses accumulates zombies for the life of the container. `--init` makes PID 1 a
    /// real reaper instead.
    ///
    /// `--runtime <name>` (optional) — the container runtime. Unset ⇒ the daemon default (`runc`,
    /// which shares the host kernel). The v1 posture sets `runsc` (gVisor) on Linux so the payload
    /// runs against a userspace kernel, not the host one; a Mac seat leaves it unset (the platform VM
    /// is the boundary there). The named runtime must be registered with the daemon, or the run fails
    /// at spawn — a fail-closed the seller boot doctor is meant to catch first.
    ///
    /// `extra_mounts` — further read-write mounts ([`ExtraMount`]) after the workdir. Empty for a
    /// plain agent launch. The container-delivery launch passes its exchange directory, which lives
    /// OUTSIDE the workdir so the deliverable never contains it; a held tool passes the job's own
    /// socket directory out of the holder's runtime volume.
    fn run_argv(
        &self,
        agent_command: &[String],
        job: &JobLaunch<'_>,
        extra_mounts: &[ExtraMount],
    ) -> Vec<String> {
        let mut argv: Vec<String> = vec!["docker".into(), "run".into(), "-i".into()];
        // Runtime first, so it is unambiguously a `docker run` flag and not read as the image.
        if let Some(runtime) = &self.runtime {
            argv.push("--runtime".into());
            argv.push(runtime.clone());
        }
        // ⛔ There is deliberately NO `--rm`, and adding one back deletes the evidence this path
        // exists to keep. `--rm` removes on container EXIT — and a job that SUCCEEDS exits promptly,
        // so the container is gone before `capture_then_remove` can read it. Capture then fails,
        // removal reports success, and that pair is by definition `evidence_lost`: on the happy path,
        // every time. `capture_then_remove` states that evidence comes first and the order is the
        // whole point; `--rm` is the one flag that makes that order unenforceable.
        //
        // `--rm` was never the cleanup story either. The driver's shutdown signals `child.id()` — the
        // outer `docker run` CLIENT, not the container (`driver/acp_driver.rs`, `shutdown`) — so on a
        // timeout or an abort the client dies, the container keeps running, and `--rm` never fires
        // anyway. Removal is owned by `capture_then_remove`, with `JobContainer`'s `Drop` as the
        // fallback ([`DropFallback::ReportSkippedThenRemove`]). Both remove BY NAME, and both capture
        // first. What survives is a hard kill of the seller between container exit and cleanup, which
        // leaves a named container a later attempt collides on loudly rather than a silent leak.
        //
        // A deterministic name is what makes the container addressable at all. This run is `-i`, not
        // `-d`, so no id is printed on stdout to read back, and without `--name`/`--label`/`--cidfile`
        // nothing downstream can inspect, log or remove THIS container rather than some container.
        // Derived from the job id (never random) exactly as `sandbox_netns::holder_name` is, for the
        // reason stated there: a stale container can then be attributed to the job that leaked it, and
        // a second attempt for the same job collides loudly instead of quietly leaking the first.
        let job_id = job_id_of(job.workdir);
        argv.push("--name".into());
        argv.push(job_container_name(&job_id));
        argv.push("--label".into());
        argv.push(format!("{JOB_LABEL}={job_id}"));
        argv.extend(
            [
                "--init",
                "--security-opt",
                "no-new-privileges",
                "--cap-drop",
                "ALL",
            ]
            .into_iter()
            .map(String::from),
        );
        argv.extend([
            "--user".into(),
            format!("{}:{}", job.uid, job.gid),
            "-v".into(),
            format!("{}:{CONTAINER_WORKDIR}", job.workdir.display()),
            "-w".into(),
            CONTAINER_WORKDIR.into(),
        ]);
        for mount in extra_mounts {
            argv.extend(mount.argv());
        }
        // The job's resolver, read-only, when containment wrote one.
        //
        // ⛔ Not a preference and not a convenience: under gVisor docker's embedded resolver at
        // `127.0.0.11` never answers, so without this file every lookup inside the job fails
        // `EAI_AGAIN` while the identical container under runc resolves fine (measured, with the raw
        // UDP datagram to `127.0.0.11:53` timing out). `--dns` cannot substitute — on a user-defined
        // network the daemon writes `nameserver 127.0.0.11` whatever it is told — so the file is the
        // lever, and `:ro` keeps a stranger's job from rewriting where its own lookups go.
        if let Some(resolv_conf) = job.resolv_conf {
            argv.push("-v".into());
            argv.push(format!("{}:/etc/resolv.conf:ro", resolv_conf.display()));
        }
        // Egress containment (#797): join the namespace a holder container already owns, where the
        // rendered policy is in force BEFORE this process exists — the rules are not applied to the
        // job, the job is started into them. `crate::sandbox_netns` establishes that; `None` here
        // means it was not established, and the job falls back to the configured network (or, unset,
        // to the daemon default — exactly the behaviour before any of this existed).
        //
        // Name resolution does NOT survive the swap on its own. A container joining a namespace gets
        // its own /etc/resolv.conf pointing at docker's embedded resolver on 127.0.0.11, and under
        // gVisor that resolver is unreachable: the sandbox terminates loopback in its own network
        // stack, so the packet never reaches the NAT rules or the daemon socket behind them
        // (measured — runsc EAI_AGAIN, runc OK, identical image and network). That is what the
        // `resolv_conf` mount above exists to fix, and `sandbox_net` still never denies loopback
        // because a runc seat continues to rely on exactly that resolver.
        match job.netns {
            Some(holder) => {
                argv.push("--network".into());
                argv.push(format!("container:{holder}"));
            }
            None => {
                if let Some(network) = &self.network {
                    argv.push("--network".into());
                    argv.push(network.clone());
                }
            }
        }
        // Credential containment (#647): when the env points the agent at the host-side proxy
        // (`…=http://host.docker.internal:<port>`), the container must be able to resolve that alias.
        // On Linux docker does not provide it by default; `--add-host …:host-gateway` maps it to the
        // host. This is the single pinhole to the proxy's host:port that #797's host-services deny must
        // preserve. Added only when something actually references the alias, so a docker run with no
        // containment carries no inert flag. "Something" is the environment OR an MCP server entry:
        // a Proxy swap vendor tool reaches the proxy through the address in its session entry, not
        // through a variable, and a seat whose ONLY contained credential is such a tool would
        // otherwise get no alias on Linux, where docker does not provide it by default.
        //
        // ⛔ NEVER under namespace containment: the daemon REFUSES the combination outright —
        // `conflicting options: custom host-to-IP mapping and the network mode` (measured, rc 125) —
        // so adding it there does not weaken containment, it prevents the job from starting at all.
        // Such a job needs no alias: `sandbox_netns` measures the address and puts the literal in the
        // env, which is also what the firewall pinhole names.
        if job.netns.is_none()
            && (job
                .env
                .iter()
                .any(|(_, value)| value.contains(crate::credential_proxy::PROXY_HOST_ALIAS))
                || job
                    .mcp_servers
                    .iter()
                    .any(|server| server.references(crate::credential_proxy::PROXY_HOST_ALIAS)))
        {
            argv.push("--add-host".into());
            argv.push(format!("{}:host-gateway", crate::credential_proxy::PROXY_HOST_ALIAS));
        }
        for (key, value) in job.env {
            argv.push("-e".into());
            argv.push(format!("{key}={value}"));
        }
        argv.push(self.image.clone());
        argv.extend_from_slice(agent_command);
        argv
    }
}

/// The agent-auth environment to carry into a container launch, read from the daemon's own
/// environment: the [`FORWARDED_AGENT_ENV`] allowlist plus anything `[sandbox] forward_env` adds.
///
/// Empty for a host executor — it already inherits the daemon's environment, so forwarding would be
/// a no-op that only made the argv longer. Only variables actually SET are returned, so an unset
/// name never becomes an empty `-e FOO=` that would override a value baked into the image.
pub fn forwarded_agent_env(policy: &SandboxPolicy) -> Vec<(String, String)> {
    forwarded_agent_env_from(policy, |key| std::env::var(key).ok())
}

/// [`forwarded_agent_env`] over an injected environment, so the allowlist can be tested without
/// mutating the process environment out from under other tests.
fn forwarded_agent_env_from(
    policy: &SandboxPolicy,
    lookup: impl Fn(&str) -> Option<String>,
) -> Vec<(String, String)> {
    let Some(extra) = policy.forward_env() else {
        return Vec::new();
    };
    let mut seen: Vec<&str> = Vec::new();
    let mut out = Vec::new();
    for key in FORWARDED_AGENT_ENV.iter().copied().chain(extra.iter().map(String::as_str)) {
        let key = key.trim();
        // An operator repeating a built-in name must not produce a doubled `-e`.
        if key.is_empty() || seen.contains(&key) {
            continue;
        }
        seen.push(key);
        if let Some(value) = lookup(key) {
            out.push((key.to_owned(), value));
        }
    }
    out
}

/// Split a non-empty argv into `(program, args)` and pair it with the session `cwd`.
fn split_argv(argv: Vec<String>, cwd: PathBuf) -> AgentLaunch {
    let mut argv = argv.into_iter();
    let program = argv
        .next()
        .expect("split_argv is only called with a non-empty argv");
    AgentLaunch {
        program,
        args: argv.collect(),
        cwd,
    }
}

/// The uid/gid an awarded job's process runs as: this daemon's own identity.
///
/// ONE expression, called by both the awarded-job path ([`run_agent_job`]) and the capability probe
/// ([`probe_launch_argv`]), so "the probe runs as the uid a job gets" is a shared call rather than a
/// comment claiming two separate reads agree. Under docker this is what reaches `docker run --user`;
/// the host executors inherit the daemon's identity anyway and ignore it.
///
/// ⚠ Deliberately NOT the owner of any directory. A directory's gid is inherited from its parent
/// when the parent is setgid, so a workdir's group can differ from the creating process's — and a
/// probe run under a gid no job ever gets would answer for an identity that does not exist.
pub fn job_identity() -> (u32, u32) {
    // SAFETY: `getuid`/`getgid` take no arguments, cannot fail, and only read the calling process's
    // own credentials.
    unsafe { (libc::getuid(), libc::getgid()) }
}

/// The argv that runs `probe_command` in the JOB execution environment under `policy` (#802).
///
/// **This is [`SandboxPolicy::launch`], never [`SandboxPolicy::wrap`], and that is the whole point.**
/// `wrap` yields no argv under docker, because a container launch is not expressible as a bare host
/// argv — it needs the per-job mount, uid and env. A probe built on `wrap` therefore cannot reach a
/// docker seat at all, and the ONLY safe reading of that absence is "not proven": running the bare
/// command instead would execute it on the HOST while jobs run inside a container, advertising a
/// capability the job will not have. `launch` is total over all three executors, so the probe reaches
/// every one of them without a fallback existing to be taken.
///
/// ⚠ **This function constructs no argv of its own.** It supplies a [`JobLaunch`] and returns what
/// the awarded-job path would be given for the same inputs. That is deliberate and load-bearing: a
/// second container-argv builder is how the two drift, and a bad launcher argv does not fail one
/// probe — it fails every job the seat is offered (#357). There is one builder, and the probe is
/// merely another caller of it.
///
/// `workdir` is a throwaway directory the caller creates and removes, and a missing one is REFUSED
/// rather than passed through. Measured: with a non-existent bind source, docker creates it as
/// `uid=0 gid=0 mode=755`, and the container — running as the job's uid — then cannot write its own
/// workdir. That failure is silent for the `--version` probes this renders, because a version check
/// writes nothing and still exits 0, so the probe would answer correctly while standing in an
/// environment no job would ever get. The guard costs one stat and removes the whole class.
///
/// The probe carries **no environment** — not the delivery identity, not the forwarded credential
/// allowlist. It asks whether a binary resolves, which needs no secret, so none is put where a
/// container could read it. It also claims **no egress containment** (`netns: None`), because none
/// was established for it.
///
/// ⚠ What a proven token means is bounded by exactly this: the command resolved in this environment
/// at the moment of the probe. It does not mean a build will succeed, and the environment can change
/// before a job arrives.
///
/// ⚠ That moment is ONCE, AT SEAT START. The probe does not repeat, so the advertisement is bounded
/// by the seat's UPTIME, not by any cadence — every beat for the life of the process republishes
/// this one measurement. `docs/protocol-v1.md` §4.5.4 is normative; giving the probe a bounded
/// cadence is #891.
pub fn probe_launch_argv(
    policy: &SandboxPolicy,
    probe_command: &[String],
    workdir: &Path,
) -> Result<Vec<String>, ExecError> {
    if !workdir.is_dir() {
        return Err(ExecError::Config(format!(
            "the probe workdir {} does not exist — docker would create the bind source as root and \
             the probe would run in a workdir the job's uid cannot write",
            workdir.display()
        )));
    }
    let (uid, gid) = job_identity();
    let job = JobLaunch {
        workdir,
        env: &[],
        uid,
        gid,
        netns: None,
        mcp_servers: &[],
        resolv_conf: None,
    };
    let launch = policy.launch(probe_command, &job)?;
    let mut argv = Vec::with_capacity(launch.args.len() + 1);
    argv.push(launch.program);
    argv.extend(launch.args);
    Ok(argv)
}

/// A wall-clock bound generous enough for a `--version` or a cold container start, short enough that a
/// stuck probe cannot hold the pre-advertise path open.
pub const CAPABILITY_PROBE_TIMEOUT: Duration = Duration::from_secs(30);

/// How long the best-effort container removal after a docker probe gets before it too is abandoned.
const PROBE_CLEANUP_TIMEOUT: Duration = Duration::from_secs(10);

/// Run one already-rendered probe argv and report its outcome (#784).
///
/// The spawn half of the capability probe, kept here with the rest of the process machinery. `argv`
/// is ALREADY rendered for the job environment by [`probe_launch_argv`] — this function must never
/// render, because doing it in two places is how one of them ends up not doing it.
///
/// Return values carry the distinction the whole field rests on:
/// - `Ok(true)` — the command ran and exited 0: the capability is proven.
/// - `Ok(false)` — the command ran and exited non-zero, or (under a pass-through policy) the target
///   binary was absent: the capability is simply not present. Omit the token.
/// - `Err(_)` — the probe could not be measured at all (launcher missing, timeout). The caller must
///   treat this as a boot failure, never as a silent "no", because a buyer commits sats on this field.
///
/// Output is discarded (`--version` text is not the evidence, the exit status is) and never inherited,
/// so a probe cannot scribble on the operator's console.
///
/// `host_cwd` is the directory the spawned child runs in, and it is the HOST-side probe workdir —
/// the same path [`probe_launch_argv`] validated and handed to the policy. A job's agent session
/// starts in its own workdir, so a probe that runs from wherever the daemon happens to sit answers
/// for a directory no job ever gets: a cwd-sensitive wrapper or a toolchain that reads a local
/// config file resolves differently, and the token it produces describes the daemon's environment
/// rather than the job's.
///
/// ⚠ **NOT [`AgentLaunch::cwd`], and the difference is not cosmetic.** For a docker policy that
/// field is [`CONTAINER_WORKDIR`] — an IN-CONTAINER path that does not exist on this host, because
/// the container reaches its workdir through the bind mount and `-w`. The child spawned here is
/// `docker` ITSELF, running on the host, so giving it the container's path fails to spawn and every
/// docker probe becomes an error. The host path is correct for all three executors at once: it is
/// where a pass-through or launcher probe genuinely runs, and for docker it is the CLI's own cwd,
/// which the container never sees.
///
/// `timeout` bounds the run; on expiry the child is killed and reaped. `executor` tells this function
/// WHAT it just spawned, which is the one thing an argv cannot say for itself — see [`ProbeExecutor`].
///
/// ⚠ This is a MEASUREMENT, not a gate: it answers only "did this command run cleanly HERE, NOW".
///
/// ⚠ Only ONE outcome is allowed to answer "absent": a pass-through spawn that failed with
/// `NotFound`, against a workdir confirmed usable. Everything else that is not a clean run is an
/// error. See [`spawn_error_proves_absence`] — the kinds do not partition the way they read.
pub fn probe_command_outcome(
    argv: &[String],
    host_cwd: &Path,
    timeout: Duration,
    executor: &ProbeExecutor,
) -> Result<bool, ProbeRunError> {
    probe_command_outcome_with(argv, host_cwd, timeout, executor, force_remove_argv)
}

/// [`probe_command_outcome`] with the container-removal argv supplied by the caller.
///
/// The seam exists because the cleanup FAILURE path cannot be staged against real docker: `docker
/// rm -f` is idempotent and exits 0 for a container that is not there, and (measured on this host)
/// even for a syntactically invalid name. Pointing this at a stub CLI is what lets a test drive a
/// removal that genuinely fails and prove the error travels, rather than asserting the decision
/// function in isolation and leaving the wiring to inspection.
///
/// Production has exactly one caller and it passes [`force_remove_argv`].
fn probe_command_outcome_with(
    argv: &[String],
    host_cwd: &Path,
    timeout: Duration,
    executor: &ProbeExecutor,
    cleanup_argv: impl Fn(&str) -> Vec<String>,
) -> Result<bool, ProbeRunError> {
    let Some((program, args)) = argv.split_first() else {
        return Err(ProbeRunError::EmptyArgv);
    };
    let spawned = std::process::Command::new(program)
        .args(args)
        .current_dir(host_cwd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    let mut child = match spawned {
        Ok(child) => child,
        // The workdir is checked BEFORE the error kind is read, for every executor, because a bad
        // workdir counterfeits both interesting kinds: a missing one fails with `NotFound` and a
        // non-directory with `NotADirectory`, whatever the target is. Diagnosing that as a missing
        // launcher would send an operator to check docker for a directory problem.
        //
        // This runs only on the error path, so a healthy probe pays nothing for it — and it races the
        // right way. Checking AFTER the spawn error means a workdir that vanishes in between
        // classifies as a loud `WorkdirUnusable` rather than a silent absence; the opposite race, a
        // broken workdir repairing itself mid-error-path, has no author in a directory the probe owns.
        Err(error) => {
            if !host_cwd.is_dir() {
                return Err(ProbeRunError::WorkdirUnusable {
                    path: host_cwd.to_path_buf(),
                });
            }
            // Only a PASS-THROUGH policy spawns the probe target itself, so only there CAN a failure
            // to spawn be the honest "not proven" — and only for the one kind that establishes it.
            // Under a launcher or docker the program is the WRAPPER, and its absence says nothing
            // whatever about the target: the probe never ran.
            return match executor {
                ProbeExecutor::PassThrough if spawn_error_proves_absence(&error) => Ok(false),
                ProbeExecutor::PassThrough => Err(ProbeRunError::TargetUnspawnable(error)),
                ProbeExecutor::Launcher | ProbeExecutor::Docker { .. } => {
                    Err(ProbeRunError::LauncherUnspawnable(error))
                }
            };
        }
    };

    let deadline = Instant::now() + timeout;
    let outcome = loop {
        match child.try_wait() {
            Ok(Some(status)) => break executor.classify(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break Err(ProbeRunError::TimedOut { after: timeout });
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(error) => break Err(ProbeRunError::Wait(error)),
        }
    };

    // The job container has no `--rm`, so a docker probe leaves a stopped (or, on timeout, running)
    // container behind. Remove it by its deterministic name before returning. Bounded, so teardown
    // cannot hang the pre-advertise path — but NOT best-effort: see `CleanupFailed`.
    let cleanup = match executor {
        ProbeExecutor::Docker { container } => {
            match run_bounded_nulled(&cleanup_argv(container), PROBE_CLEANUP_TIMEOUT) {
                Ok(true) => None,
                Ok(false) => Some("`docker rm -f` exited non-zero".to_owned()),
                Err(error) => Some(error.to_string()),
            }
        }
        ProbeExecutor::PassThrough | ProbeExecutor::Launcher => None,
    };

    settle_probe(outcome, cleanup, executor.container())
}

/// Fold a finished probe's own outcome together with whatever its cleanup did.
///
/// Split out because the interesting cases are the ones that are awkward to stage for real: a
/// removal that genuinely fails needs a container docker refuses to delete, and `docker rm -f` is
/// idempotent — it exits 0 for a container that is simply not there, which is the easy case to
/// simulate and the wrong one. This is the whole decision, and it is decided here so it can be
/// asserted directly.
///
/// The wiring into it is covered too, through [`probe_command_outcome_with`]: real docker cannot
/// stage a failing removal (`docker rm -f` is idempotent — measured on this host, it exits 0 both for
/// an absent container and for a syntactically invalid name), so the tests point the cleanup argv at
/// a stub CLI instead and drive both directions through the actual runner.
fn settle_probe(
    outcome: Result<bool, ProbeRunError>,
    cleanup: Option<String>,
    container: Option<&str>,
) -> Result<bool, ProbeRunError> {
    match (outcome, cleanup) {
        // The probe's own failure is the more informative one, and it is also the likely CAUSE of
        // the removal failing: a run that never started leaves no container to remove. An operator
        // needs "check your daemon and your image", not "a container could not be removed".
        (Err(error), _) => Err(error),
        (Ok(_), Some(detail)) => Err(ProbeRunError::CleanupFailed {
            container: container.unwrap_or_default().to_owned(),
            detail,
        }),
        (Ok(proven), None) => Ok(proven),
    }
}

/// What a rendered probe argv actually spawns — the fact the argv itself cannot carry.
///
/// It exists because the two questions a probe answers have DIFFERENT answers per executor, and both
/// were previously inferred from one nullable container name:
///
/// - **A failure to spawn.** Under a pass-through policy the spawned program IS the probe target, so
///   its absence is the honest "no". Under a launcher or docker it is the WRAPPER, and its absence
///   says nothing about the target at all.
/// - **A non-zero exit.** Under docker the exit status may belong to the RUNTIME rather than to the
///   command — see [`DOCKER_CLI_FAILURE`].
///
/// `Some(container)`/`None` could answer neither honestly. A launcher policy has no container, so it
/// was indistinguishable from pass-through, and an unspawnable launcher reported as a missing
/// toolchain. Naming the executor makes both distinctions structural rather than inferred.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProbeExecutor {
    /// The probe target runs directly: the spawned program IS the target.
    PassThrough,
    /// The target runs inside a launcher program that is not itself the target.
    Launcher,
    /// The target runs in a container the probe must remove afterwards, by this deterministic name.
    Docker { container: String },
}

impl ProbeExecutor {
    /// The executor `policy` will use for a probe in `workdir`.
    ///
    /// A `launcher` policy with an EMPTY launcher argv is pass-through and is reported as such: it
    /// spawns the target directly, so a spawn failure there really is the target's absence. Reading
    /// the mode rather than the argv would misclassify exactly the configuration an operator writes
    /// when they turn a launcher off.
    pub fn for_policy(policy: &SandboxPolicy, workdir: &Path) -> Self {
        match probe_container_name(policy, workdir) {
            Some(container) => Self::Docker { container },
            None if policy.launcher().is_empty() => Self::PassThrough,
            None => Self::Launcher,
        }
    }

    /// The container this executor must remove after a probe, if any.
    pub fn container(&self) -> Option<&str> {
        match self {
            Self::Docker { container } => Some(container.as_str()),
            Self::PassThrough | Self::Launcher => None,
        }
    }

    /// Turn one finished probe's exit status into an answer about the CAPABILITY, or into the
    /// refusal to answer.
    ///
    /// A SIGNAL kill is checked first and under every executor. A signalled process has no exit code
    /// of its own, so `success()` is false and the old reading made an OOM-killed `cargo` say "rust
    /// is not installed" — a measurement the process never got far enough to make. This is where that
    /// happens, NOT in the spawn arm: the child spawned fine and then died, so no amount of care
    /// about spawn errors reaches it.
    ///
    /// Past that, only docker separates the remaining two. A host executor's status belongs to the
    /// target by construction, so a non-zero exit is the target's own and means the capability is
    /// absent.
    fn classify(&self, status: std::process::ExitStatus) -> Result<bool, ProbeRunError> {
        if let Some(signal) = terminating_signal(status) {
            return Err(ProbeRunError::KilledBySignal { signal });
        }
        match self {
            Self::PassThrough | Self::Launcher => Ok(status.success()),
            Self::Docker { .. } => match status.code() {
                Some(DOCKER_CLI_FAILURE) => Err(ProbeRunError::RuntimeFailure {
                    code: DOCKER_CLI_FAILURE,
                }),
                _ => Ok(status.success()),
            },
        }
    }
}

/// The signal that terminated `status`, or `None` if it exited on its own.
///
/// Note this is deliberately NOT `status.code().is_none()`. A timed-out probe is killed by this code
/// and would look identical, but that path never reaches [`ProbeExecutor::classify`] — it breaks with
/// `TimedOut` before classification, which is the more specific diagnosis and must stay that way.
#[cfg(unix)]
fn terminating_signal(status: std::process::ExitStatus) -> Option<i32> {
    std::os::unix::process::ExitStatusExt::signal(&status)
}

#[cfg(not(unix))]
fn terminating_signal(_status: std::process::ExitStatus) -> Option<i32> {
    None
}

/// Whether a spawn failure ESTABLISHES that the probe target is not installed.
///
/// ⚠ The kinds do not partition the way they read, and the difference decides whether a seat
/// under-advertises silently or fails loudly. Measured on this host with `Command::spawn`, each case
/// run against a positive control:
///
/// - target absent, workdir fine ⇒ `NotFound`
/// - target present and executable, workdir UNSEARCHABLE ⇒ `PermissionDenied`
/// - target present but NOT executable, workdir fine ⇒ `PermissionDenied`
/// - target present, workdir MISSING ⇒ `NotFound`
/// - target present, workdir is a FILE ⇒ `NotADirectory`
///
/// So `PermissionDenied` cannot mean "absent": a fine target behind an unsearchable directory
/// produces the identical kind. `NotFound` only means "absent" once the workdir has been eliminated
/// as its cause, which is why the caller checks the workdir BEFORE calling this.
fn spawn_error_proves_absence(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::NotFound
}

/// Spawn `argv` with every stdio nulled and wait at most `timeout`, killing and reaping on expiry.
/// Used for the probe's own container cleanup, so even teardown cannot hang the pre-advertise path.
fn run_bounded_nulled(argv: &[String], timeout: Duration) -> Result<bool, ProbeRunError> {
    let Some((program, args)) = argv.split_first() else {
        return Ok(false);
    };
    let mut child = std::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(ProbeRunError::LauncherUnspawnable)?;
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status.success()),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(ProbeRunError::TimedOut { after: timeout });
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(error) => return Err(ProbeRunError::Wait(error)),
        }
    }
}

/// The deterministic container name a docker probe in `workdir` will create, or `None` when the policy
/// is not docker. The same value [`probe_launch_argv`] embeds as `--name`, exposed so a caller can
/// force-remove that exact container after the probe. See [`probe_command_outcome`].
pub fn probe_container_name(policy: &SandboxPolicy, workdir: &Path) -> Option<String> {
    policy
        .docker_image()
        .map(|_| job_container_name(&job_id_of(workdir)))
}

/// The per-job working directory under the home (`$MAXPLAYER_HOME/seller-jobs/<job_id>`).
pub fn job_workdir(home: &MaxplayerHome, job_id: &str) -> PathBuf {
    home.root.join("seller-jobs").join(job_id)
}

/// An owned throwaway workdir for the boot capability probe, removed when this value drops (#784).
///
/// It lives under the seller-jobs root — the same place a real job's workdir lives — so the probe runs
/// where jobs run, not beside the seller process. The leaf is unique across SEATS and BOOTS
/// (`capability-probe-<pid>-<nanos>`): two seats on one host differ by pid, and one seat across two
/// boots differs by the nanosecond stamp. That uniqueness is load-bearing beyond tidiness, because the
/// leaf also feeds docker's deterministic container name ([`probe_container_name`]) — two seats sharing
/// a leaf would collide on that name, and a boot that reused a prior boot's leaf could adopt a stale
/// container.
///
/// RAII rather than a caller-remembered cleanup: the probe runs on the pre-advertise path, which has
/// several early-return and `?` points, and a leaked probe dir under seller-jobs is indistinguishable
/// from a real job's. `Drop` removes the tree on every exit, including an unwind.
pub struct ProbeWorkdir {
    path: PathBuf,
}

impl ProbeWorkdir {
    /// Create the unique probe workdir under `$MAXPLAYER_HOME/seller-jobs/`. Fails loudly: a workdir
    /// that cannot be created means the probe cannot run in the environment a job would, and the caller
    /// must refuse to advertise rather than probe somewhere a job never stands.
    pub fn create(home: &MaxplayerHome) -> std::io::Result<Self> {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let leaf = format!("capability-probe-{}-{}", std::process::id(), nanos);
        let path = home.root.join("seller-jobs").join(leaf);
        std::fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    /// The directory to hand [`probe_launch_argv`] as the probe workdir.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for ProbeWorkdir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// The job id a workdir belongs to — the inverse of [`job_workdir`]'s last component.
///
/// Used to name per-job docker objects after the job that owns them, so a leaked one can be
/// attributed instead of merely noticed. Sanitised to what docker accepts in a container name
/// (`[a-zA-Z0-9][a-zA-Z0-9_.-]*`), and never empty: a workdir with no usable final component would
/// otherwise produce a name docker rejects at the moment containment is being established.
pub(crate) fn job_id_of(workdir: &Path) -> String {
    let raw = workdir.file_name().and_then(|name| name.to_str()).unwrap_or_default();
    let cleaned: String = raw
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '-' { c } else { '-' })
        .collect();
    let cleaned = cleaned.trim_start_matches(['.', '-', '_']).to_owned();
    if cleaned.is_empty() {
        "unattributed".to_owned()
    } else {
        cleaned
    }
}

/// The label a job container carries, so a leaked one can be attributed and listed.
///
/// Mirrors [`crate::sandbox_netns::HOLDER_LABEL`] deliberately: the holder and the job container are
/// two per-job docker objects with ONE naming story, not two.
pub const JOB_LABEL: &str = "ai.maxplayer.job";

/// The job container's name for `job_id`.
///
/// Derived from the job id rather than random, for the reasons stated on
/// [`crate::sandbox_netns::holder_name`]: a stale container can be attributed to the job that leaked
/// it, and a second attempt for the same job collides loudly instead of quietly leaking the first.
pub fn job_container_name(job_id: &str) -> String {
    format!("maxplayer-job-{job_id}")
}

/// The directory a job's captured diagnostics are written to: `$MAXPLAYER_HOME/seller-diagnostics/<job_id>`.
///
/// ⛔ **Deliberately NOT inside the job workdir, and this is a containment property rather than
/// tidiness.** The workdir is the ONE host path bind-mounted into the container
/// (`-v <workdir>:<CONTAINER_WORKDIR>`, read-write), so a stranger's job can read and overwrite
/// anything there. Evidence about a job must not be writable by that job — capture written into the
/// mount could be edited by the very run it indicts.
///
/// ⚠ **And the file mode does NOT substitute for this.** The container runs `--user` with
/// [`job_identity`] — the daemon's OWN uid — so inside the mount the job is the same uid that wrote
/// the capture, and `0600` grants it full access. The owner-only mode below protects these files from
/// OTHER users on a shared host; only being outside the mount protects them from the job itself. Two
/// different threats, and only one of them is answered by a permission bit.
///
/// Derived by inverting [`job_workdir`] rather than taking a new parameter, and the inversion is
/// CHECKED: the middle component must be `seller-jobs`, or this is not a path `job_workdir` built and
/// `None` is returned instead of a guess. A wrong directory here would scatter diagnostics somewhere
/// nobody looks, which reads exactly like the capture never ran.
fn job_diagnostics_dir(workdir: &Path) -> Option<PathBuf> {
    let jobs_dir = workdir.parent()?;
    if jobs_dir.file_name()? != "seller-jobs" {
        return None;
    }
    let job_id = job_id_of(workdir);
    Some(jobs_dir.parent()?.join("seller-diagnostics").join(job_id))
}

/// `docker inspect` argv for the job container, **field-selected**.
///
/// ⛔ **Never a bare `docker inspect`.** Its JSON embeds `Config.Env`, and on a run WITHOUT credential
/// containment that carries the real `ANTHROPIC_API_KEY` (the `-e` pairs this module builds). A
/// capture file is written to disk and read later by a human, so a bare inspect would persist a live
/// credential to a file forever. Naming the fields makes the credential absent BY CONSTRUCTION rather
/// than scrubbed afterwards — the difference between a guarantee and a filter that has to be right.
///
/// The fields are the ones that answer *why did this job fail*: terminal state and exit code,
/// OOM-kill (the failure that looks like a silent hang), docker's own error string, the start/finish
/// instants, and the network mode (which names the holder it was joined to).
pub fn inspect_argv(name: &str) -> Vec<String> {
    [
        "docker",
        "inspect",
        "--format",
        "status={{.State.Status}} exit_code={{.State.ExitCode}} oom_killed={{.State.OOMKilled}} \
         error={{printf \"%q\" .State.Error}} started_at={{.State.StartedAt}} \
         finished_at={{.State.FinishedAt}} network_mode={{.HostConfig.NetworkMode}} \
         image={{.Config.Image}}",
        name,
    ]
    .into_iter()
    .map(String::from)
    .collect()
}

/// `docker logs` argv for the job container — the agent's own stdout/stderr.
///
/// `--timestamps` because the question a capture answers is usually *when did it stop*, and the
/// container's clock is the only one that saw it.
pub fn logs_argv(name: &str) -> Vec<String> {
    ["docker", "logs", "--timestamps", name]
        .into_iter()
        .map(String::from)
        .collect()
}

/// `docker rm` argv that removes the job container by exact name.
///
/// `--force` because the container this exists for is one that is still RUNNING: the client died and
/// `--rm` never fired, so a plain `rm` would refuse. `--volumes` matches the holder's teardown.
pub fn force_remove_argv(name: &str) -> Vec<String> {
    ["docker", "rm", "--force", "--volumes", name]
        .into_iter()
        .map(String::from)
        .collect()
}

/// Header names whose VALUE is a credential and must never reach a capture file.
const SENSITIVE_HEADERS: &[&str] = &[
    "authorization",
    "proxy-authorization",
    "x-api-key",
    "api-key",
    "cookie",
    "set-cookie",
];

/// The marker a redacted span is replaced by. Matches the crate's existing `<redacted…>` convention
/// (see `wallet_ops`), so one grep finds every redaction the daemon has ever written.
const REDACTION_MARKER: &str = "<redacted>";

/// Strip credentials out of captured text before it is written to disk.
///
/// Three passes, because a credential reaches a log by three different routes and each needs its own:
///
/// 1. **Exact values.** `secrets` holds the live credential values this run actually forwarded. Any
///    verbatim occurrence is replaced. This is the only pass that can catch a token in a shape nobody
///    anticipated, which is why the caller passes values rather than relying on patterns.
/// 2. **Header lines.** Everything after the colon on a [`SENSITIVE_HEADERS`] line goes, so an agent
///    that logs its own outgoing request does not persist the header value.
/// 3. **Token shapes.** `sk-`-prefixed runs, which is what every vendor key in
///    [`CONTAINED_CREDENTIALS`] looks like — the backstop for a credential this daemon never held and
///    so could not list in `secrets` (one the job brought itself).
///
/// ⚠ Pass 1 is the load-bearing one and passes 2 and 3 are backstops. A redactor built only on
/// patterns answers "I found no credential" identically whether the text is clean or merely
/// unfamiliar — so the values are supplied, never inferred.
///
/// Short `secrets` entries are ignored: a 3-character "secret" would redact ordinary prose and the
/// resulting file would be useless for the diagnosis it exists to serve.
pub fn redact(text: &str, secrets: &[String]) -> String {
    const MIN_SECRET_LEN: usize = 8;
    let mut out = text.to_owned();
    for secret in secrets {
        let secret = secret.trim();
        if secret.len() >= MIN_SECRET_LEN {
            out = out.replace(secret, REDACTION_MARKER);
        }
    }
    let mut lines: Vec<String> = Vec::new();
    for line in out.lines() {
        match line.split_once(':') {
            Some((head, _)) if SENSITIVE_HEADERS.contains(&head.trim().to_ascii_lowercase().as_str()) => {
                lines.push(format!("{head}: {REDACTION_MARKER}"))
            }
            _ => lines.push(redact_token_shapes(line)),
        }
    }
    lines.join("\n")
}

/// Replace `sk-…` runs in one line. Split out so [`redact`] reads as its three passes.
fn redact_token_shapes(line: &str) -> String {
    /// Shortest `sk-` run treated as a token. Vendor keys are far longer; this only has to be long
    /// enough that a literal "sk-" in prose is left alone.
    const MIN_TOKEN_LEN: usize = 16;
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(at) = rest.find("sk-") {
        let (before, from_token) = rest.split_at(at);
        out.push_str(before);
        let token_len = from_token
            .char_indices()
            .find(|(index, c)| *index > 0 && !(c.is_ascii_alphanumeric() || *c == '-' || *c == '_'))
            .map_or(from_token.len(), |(index, _)| index);
        if token_len >= MIN_TOKEN_LEN {
            out.push_str(REDACTION_MARKER);
        } else {
            out.push_str(&from_token[..token_len]);
        }
        rest = &from_token[token_len..];
    }
    out.push_str(rest);
    out
}

/// One `docker` invocation, injected so the cleanup ORDER can be observed in a test.
///
/// The effectful implementation is [`RealDockerCli`]. This is a seam rather than a direct
/// `Command::new("docker")` for one reason: the property that matters here is a SEQUENCE — capture
/// strictly before removal — and a sequence cannot be checked by reading the source, only by
/// recording what was called. See `sandbox_netns` for the sibling style where the argv builders are
/// pure and unit-tested; this adds the one seam that style leaves untestable.
pub trait DockerCli {
    /// Run `argv`, returning combined output on success or a message on failure.
    fn run(&mut self, argv: &[String]) -> Result<String, String>;
}

/// The real `docker` runner: a blocking `std::process::Command`.
///
/// Synchronous, like [`crate::sandbox_netns::NetnsHolder`]'s teardown and for the same reason — this
/// runs on paths that include a panicking or aborted job, where a spawned task can be dropped by a
/// shutting-down runtime.
pub struct RealDockerCli;

impl DockerCli for RealDockerCli {
    fn run(&mut self, argv: &[String]) -> Result<String, String> {
        let (program, args) = argv.split_first().ok_or("an empty docker argv")?;
        let done = std::process::Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::null())
            .output()
            .map_err(|error| format!("could not run `{program}`: {error}"))?;
        let stdout = String::from_utf8_lossy(&done.stdout).trim().to_owned();
        let stderr = String::from_utf8_lossy(&done.stderr).trim().to_owned();
        match done.status.code() {
            Some(0) => Ok(stdout),
            Some(code) => Err(format!(
                "exit {code}: {}",
                if stderr.is_empty() { &stdout } else { &stderr }
            )),
            None => Err("killed by a signal".to_string()),
        }
    }
}

/// What became of a container's evidence.
///
/// ⚠ **Three states rather than two, because "this job has no diagnostics" is two different facts.**
/// A capture that FAILED means evidence existed and was lost — an alarm worth waking someone for. A
/// capture deliberately not attempted is a policy decision with nothing wrong in it. Collapsing the
/// two makes [`CleanupReport::evidence_lost`] fire on every self-probe, and an alarm that fires on
/// the common case is one nobody still reads by the time it means something.
#[derive(Debug)]
pub enum CaptureOutcome {
    /// Diagnostics were written into this directory.
    Written(PathBuf),
    /// Capture was not attempted, by policy. Carries a FIXED marker ([`CAPTURE_SKIPPED_PROBE`])
    /// rather than prose, because it is what an operator greps for when a run has no diagnostics.
    SkippedByPolicy(&'static str),
    /// Capture was attempted and failed, with the reason.
    Failed(String),
}

/// What cleanup did, with capture and removal reported **independently**.
///
/// ⚠ Two fields and not one, deliberately. A single status collapses "evidence saved but the
/// container is still there" and "container gone, evidence lost" into one word — and those want
/// opposite responses. A caller that only ever reads a combined verdict cannot tell an orphan from a
/// blind spot.
#[derive(Debug)]
pub struct CleanupReport {
    /// Where the diagnostics were written, or why they were not.
    pub capture: CaptureOutcome,
    /// Whether the exact job container is gone, or why it is not.
    pub removal: Result<(), String>,
}

impl CleanupReport {
    /// The one state nothing else can recover from: the container is gone AND evidence that was
    /// meant to exist was not saved. Named so a caller can act on it rather than re-deriving it from
    /// two fields.
    ///
    /// A [`CaptureOutcome::SkippedByPolicy`] is deliberately NOT this. Nothing was lost where
    /// nothing was going to be captured, and counting it here would bury the one real signal under
    /// the most frequent event on the node.
    pub fn evidence_lost(&self) -> bool {
        matches!(self.capture, CaptureOutcome::Failed(_)) && self.removal.is_ok()
    }
}

/// Which cleanup a run's container gets.
///
/// The discriminator is [`AgentRunTimeout`], which the caller already has to pass — a run that
/// carries a job deadline is an awarded job, and one that carries a probe limit is the node probing
/// itself. No new parameter, and no way for a caller to hold the two apart incorrectly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CleanupPolicy {
    /// Capture the diagnostics, then remove: an awarded job, whose failure someone must be able to
    /// explain after the fact.
    CaptureThenRemove,
    /// Remove without capturing: a self-probe.
    RemoveOnly,
    /// Session jobs (docs/specs/session-jobs.md §5.2 step 2): capture the diagnostics, then KEEP the
    /// stopped container for the next turn. Session GC owns its removal from here on.
    CaptureThenPark,
}

/// The cleanup a run under `timeout` gets.
///
/// **Awarded jobs capture; self-probes do not, and the asymmetry is the point.** A probe runs on
/// every harness at boot and again on every re-probe, minting a FRESH job id each time
/// (`seller_node::run::mint_probe_identity` stamps the clock into its `dir_label`). Capturing each
/// one writes a new directory under `seller-diagnostics/` that nothing ever prunes — the probe's own
/// cleanup removes its WORKDIR, and diagnostics are a deliberate sibling of that, out of the
/// container's reach ([`job_diagnostics_dir`]). Unbounded growth on the seller's own disk, in
/// exchange for the diagnostics of a run whose verdict is already reported in full through
/// `ProbeAttempt`.
///
/// What a probe keeps is REMOVAL. The leak this whole path exists to close — a driver shutdown kills
/// the `docker run` client while the container keeps running — is not specific to awarded jobs, and
/// an abandoned probe container leaks exactly the same way.
pub fn cleanup_policy(timeout: AgentRunTimeout) -> CleanupPolicy {
    match timeout {
        AgentRunTimeout::JobDeadline { .. } => CleanupPolicy::CaptureThenRemove,
        AgentRunTimeout::HarnessProbe(_) => CleanupPolicy::RemoveOnly,
    }
}

/// Capture the job container's diagnostics, THEN remove it.
///
/// **Evidence first, and the order is the whole point.** The tree already states this rule for the
/// containment sidecar (`sandbox_netns::sidecar_argv`: *"`--rm` is safe here specifically because the
/// caller captures stdout and stderr before the container is removed; the evidence is in hand before
/// the container is gone"*). This is that rule applied to the job container, which is the one place it
/// was missing.
///
/// Writes, owner-only, into `dir`:
/// - `inspect.txt` — the field-selected state ([`inspect_argv`]);
/// - `logs.txt` — the container's own stdout/stderr, redacted ([`logs_argv`], [`redact`]);
/// - `event-log.jsonl` — a copy of the run's maxplayer event log, redacted, so the bundle is
///   self-contained. The original stays in the workdir; this is a copy, not a move, because the
///   workdir's own copy is what the delivery path already excludes and nothing here should change that.
///
/// **A capture failure never silently becomes a clean removal.** Every leg's outcome is recorded, and
/// removal is attempted regardless — a container left running is a resource leak that also blocks the
/// next attempt on the same job id, so refusing to remove it would trade one failure for two. What the
/// caller must not be able to do is read "removed" and infer "captured", which is why
/// [`CleanupReport`] keeps them apart and [`CleanupReport::evidence_lost`] names the bad pair.
pub fn capture_then_remove<D: DockerCli>(
    cli: &mut D,
    name: &str,
    dir: &Path,
    event_log: Option<&Path>,
    secrets: &[String],
) -> CleanupReport {
    let capture = match capture_into(cli, name, dir, event_log, secrets) {
        Ok(at) => CaptureOutcome::Written(at),
        Err(error) => CaptureOutcome::Failed(error),
    };
    // Attempted on BOTH branches. See the doc comment: not removing would leave a running container
    // AND a name collision for the next attempt.
    let removal = cli.run(&force_remove_argv(name)).map(|_| ());
    CleanupReport { capture, removal }
}

/// The capture half of [`capture_then_remove`], split out so the `?` shorthand can be used without
/// letting an early return skip the removal.
fn capture_into<D: DockerCli>(
    cli: &mut D,
    name: &str,
    dir: &Path,
    event_log: Option<&Path>,
    secrets: &[String],
) -> Result<PathBuf, String> {
    std::fs::create_dir_all(dir)
        .map_err(|error| format!("could not create the diagnostics directory {}: {error}", dir.display()))?;
    restrict_to_owner(dir, 0o700)?;

    let inspect = cli.run(&inspect_argv(name))?;
    write_owner_only(&dir.join("inspect.txt"), &redact(&inspect, secrets))?;
    // `docker logs` on a container that produced nothing exits 0 with empty output; an error here is a
    // real failure to READ the logs, which is exactly the case that must not be reported as captured.
    let logs = cli.run(&logs_argv(name))?;
    write_owner_only(&dir.join("logs.txt"), &redact(&logs, secrets))?;
    if let Some(path) = event_log {
        // Absent is normal — the run can fail before the driver writes its first event — so a missing
        // event log is not a capture failure. An UNREADABLE one is.
        match std::fs::read_to_string(path) {
            Ok(events) => write_owner_only(&dir.join("event-log.jsonl"), &redact(&events, secrets))?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!("could not read the event log {}: {error}", path.display()))
            }
        }
    }
    Ok(dir.to_path_buf())
}

/// Remove the container, capturing nothing, and say in the report that this was a CHOICE.
///
/// The counterpart to [`capture_then_remove`] under [`CleanupPolicy::RemoveOnly`]. It touches the
/// filesystem not at all — no directory is created, which is the whole property: a path that creates
/// an empty directory per run is the unbounded growth this policy exists to prevent, and
/// [`capture_into`] creates its directory before it knows whether anything can be captured into it.
///
/// `reason` is recorded rather than dropped so that "this run has no diagnostics" stays
/// distinguishable from "this run's diagnostics were lost" downstream, where only the report survives.
pub fn remove_only<D: DockerCli>(cli: &mut D, name: &str, reason: &'static str) -> CleanupReport {
    CleanupReport {
        capture: CaptureOutcome::SkippedByPolicy(reason),
        removal: cli.run(&force_remove_argv(name)).map(|_| ()),
    }
}

/// Write `body` to `path` with mode `0600`, creating it.
///
/// Owner-only because the file holds a stranger's job output on a host that may run more than one
/// seat, and because the redaction above is a backstop rather than a proof: a capture file should not
/// be world-readable even when we believe it is clean.
fn write_owner_only(path: &Path, body: &str) -> Result<(), String> {
    std::fs::write(path, body)
        .map_err(|error| format!("could not write {}: {error}", path.display()))?;
    restrict_to_owner(path, 0o600)
}

/// Set `mode` on `path`. A no-op off unix, where the concept does not apply.
fn restrict_to_owner(path: &Path, mode: u32) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
            .map_err(|error| format!("could not restrict {} to its owner: {error}", path.display()))?;
    }
    #[cfg(not(unix))]
    let _ = (path, mode);
    Ok(())
}

/// The structured marker the `Drop` fallback emits. A FIXED string, because it is what an operator
/// greps for when a job has no diagnostics — a reworded marker is an unfindable record.
pub const CAPTURE_SKIPPED_MARKER: &str = "capture_skipped=drop_fallback";

/// The structured marker for a capture skipped under [`CleanupPolicy::RemoveOnly`].
///
/// ⚠ **A DIFFERENT string from [`CAPTURE_SKIPPED_MARKER`], and the two must never be merged.** They
/// record opposite things. This one says a healthy path decided there was nothing worth keeping;
/// that one says a guard fired because no explicit cleanup ever ran, which is a near-miss on the bug
/// this module exists to fix. One marker for both would make the near-miss unfindable in exactly the
/// logs where it matters, buried under one line per probe per boot.
pub const CAPTURE_SKIPPED_PROBE: &str = "capture_skipped=probe";

/// What [`JobContainer`]'s `Drop` must do, as a VALUE.
///
/// Extracted from `Drop` so the decision is testable: `Drop` itself reaches a real docker daemon and
/// cannot return a result, so a test can observe neither its outcome nor its ordering. The variants
/// are the whole permitted vocabulary — note that **none of them captures**, which is the property
/// this type exists to make structural rather than remembered.
#[derive(Debug, PartialEq, Eq)]
pub enum DropFallback {
    /// An explicit [`capture_then_remove`] already ran; the fallback issues nothing.
    Nothing,
    /// No explicit cleanup ran: emit [`CAPTURE_SKIPPED_MARKER`], THEN remove.
    ReportSkippedThenRemove,
}

/// The fallback for a guard in state `settled`.
///
/// Reporting comes first and removal second, and never the reverse: the marker is the only record
/// that will exist about this container, so it must be written while the claim is still true rather
/// than after a step that can fail or abort.
fn drop_fallback(settled: bool) -> DropFallback {
    if settled {
        DropFallback::Nothing
    } else {
        DropFallback::ReportSkippedThenRemove
    }
}

/// An RAII handle on the job container, adopted the moment the container can exist.
///
/// Mirrors [`crate::sandbox_netns::NetnsHolder`]: the guard exists from the moment the container does,
/// so a `?`, an early return or an unwind cannot leave one behind. The difference is what each guard
/// does — the holder's `Drop` is the whole teardown story, whereas this one is a REMOVE-ONLY fallback
/// for paths that never reached [`Self::settle`].
pub struct JobContainer {
    name: String,
    /// Set by [`Self::settle`] once an explicit [`capture_then_remove`] has run, so `Drop` knows
    /// whether it is the fallback or a no-op.
    settled: bool,
}

impl JobContainer {
    /// Adopt `name` under the guard. Call this where the container becomes possible, not where it
    /// becomes certain — `docker run` can fail after creating it.
    pub fn adopt(name: String) -> Self {
        Self { name, settled: false }
    }

    /// The container's name, for the commands that address it.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Record that the explicit evidence-first path has run, so `Drop` does nothing.
    pub fn settle(&mut self) {
        self.settled = true;
    }
}

impl Drop for JobContainer {
    /// Remove the container — and **only** remove it.
    ///
    /// ⛔ **Capture must never move into here, and the reason is in this crate already.**
    /// [`crate::sandbox_netns::NetnsHolder`]'s own `Drop` states it: *"Failure is logged, never
    /// propagated: `Drop` cannot return."* A capture placed in `Drop` is therefore a guard whose
    /// failure mode is SILENCE, sitting directly over the evidence it is meant to save — a capture
    /// that fails here, followed by a removal that succeeds, recreates the exact bug this work exists
    /// to fix, and reports nothing.
    ///
    /// So this path is honest about being second-best: it emits a structured
    /// `capture_skipped=drop_fallback` record BEFORE removing. Without that marker, "no diagnostics
    /// for this job" is ambiguous between *capture ran and there was nothing to find* and *the
    /// fallback removed the container before anything captured it* — two states that are
    /// byte-identical in the record and want different investigations.
    fn drop(&mut self) {
        if drop_fallback(self.settled) == DropFallback::Nothing {
            return;
        }
        // Emitted BEFORE the removal, not after: this line is the only evidence that will exist about
        // this container, so it must be written while the claim is still true rather than depending on
        // reaching the end of a path that is already the abnormal one.
        eprintln!(
            "sandbox: {CAPTURE_SKIPPED_MARKER} container={} reason=no_explicit_cleanup",
            self.name
        );
        match RealDockerCli.run(&force_remove_argv(&self.name)) {
            Ok(_) => {}
            Err(error) => eprintln!(
                "sandbox: {CAPTURE_SKIPPED_MARKER} container={} removal_failed={error}",
                self.name
            ),
        }
    }
}

/// The ONE coherent job timeout. The ACP driver's idle/response timeout is derived from the job's
/// own deadline (`--job-timeout-secs` → offer deadline → default, via [`crate::seller::job_deadline_unix`])
/// so a job has a single predictable deadline. Saturating: a non-positive remaining window yields
/// `Duration::ZERO`, which fails the run cleanly at the deadline rather than hanging.
pub fn unified_job_timeout(deadline_unix: u64, now_unix: u64) -> Duration {
    Duration::from_secs(deadline_unix.saturating_sub(now_unix))
}

/// Lets a run ask its agent, ONCE and in the same conversation, to shorten an inline answer that is
/// too long to deliver. The caller passes it only when this job may settle inline at all (the buyer
/// reads inline answers and it is not a contribution); without it a run is one turn, as before.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InlineAnswerCheck {
    pub rule: InlineAnswerRule,
    /// What the workdir is compared with to tell whether the agent left files
    /// ([`crate::seller_git::has_deliverable_tree`]).
    pub base_oid: Option<String>,
    /// The size at which the agent's WHOLE message is cut on its way to the size check: the
    /// container's outcome file. `None` on the host, which hands the message over whole.
    pub message_cut_at: Option<usize>,
}

/// Which final messages are delivered inline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InlineAnswerRule {
    /// Turn 1 of any job: a marked answer ([`crate::engine::marked_inline_answer`]).
    Answer,
    /// A session follow-up, which may also ask the buyer something
    /// ([`crate::session::session_delivery_content`]).
    SessionFollowUp,
}

#[cfg_attr(not(feature = "acp"), allow(dead_code))]
impl InlineAnswerCheck {
    /// How many bytes count against [`INLINE_ANSWER_MAX_BYTES`] if `message` is delivered inline;
    /// `None` when it would not be.
    ///
    /// [`INLINE_ANSWER_MAX_BYTES`]: crate::seller_node::run::INLINE_ANSWER_MAX_BYTES
    fn inline_size(&self, message: &str) -> Option<usize> {
        let answer = match (crate::engine::marked_inline_answer(message), self.rule) {
            (Some(answer), _) => answer,
            (None, InlineAnswerRule::Answer) => return None,
            (None, InlineAnswerRule::SessionFollowUp) => {
                crate::session::session_delivery_content(
                    false,
                    crate::session::TurnStatus::Done,
                    message,
                )?;
                message
            }
        };
        // A cut message is refused whatever its answer weighs, so it is over by what was cut. The
        // cap allows for the marker line, which the stated limit does not count.
        let whole = match self.message_cut_at {
            Some(cut) if message.len() > cut => {
                message.len() - (crate::engine::INLINE_ANSWER_MARKER.len() + 1)
            }
            _ => 0,
        };
        Some(answer.len().max(whole))
    }

    /// [`Self::inline_size`], when it is over the limit.
    fn over_limit(&self, message: &str) -> Option<usize> {
        self.inline_size(message)
            .filter(|size| *size > crate::seller_node::run::INLINE_ANSWER_MAX_BYTES)
    }
}

/// What the agent is told when its answer was too long: the size it really had, which it cannot
/// measure well itself, and both ways to deliver.
#[cfg_attr(not(feature = "acp"), allow(dead_code))]
fn shorten_answer_prompt(message: &str, size: usize) -> String {
    let limit = crate::seller_node::run::INLINE_ANSWER_MAX_BYTES;
    let question = crate::session::NEEDS_INPUT_MARKER;
    if message.trim_start().starts_with(question) {
        return format!(
            "Your question to the buyer was NOT delivered: it is {size} bytes, and the limit is \
             {limit} bytes. Ask it again now, shorter, in one message of less than {limit} bytes. \
             Put this exact line first, alone on its line:\n\
             {question}\n\
             This is the only retry. Do not repeat the work."
        );
    }
    format!(
        "Your answer was NOT delivered: it is {size} bytes, and the limit for an answer in a \
         message is {limit} bytes. Do ONE of these now:\n\
         1. Send the answer again, shortened to less than {limit} bytes. Put this exact line first, \
         alone on its line:\n\
         {marker}\n\
         and put the answer on the lines after it, as plain text.\n\
         2. If it does not fit without losing something the buyer needs, write the full answer to a \
         file in your working directory (for example ANSWER.md) and leave it on disk. The daemon \
         delivers the file.\n\
         This is the only retry. Do not repeat the work.",
        marker = crate::engine::INLINE_ANSWER_MARKER,
    )
}

/// How long the agent may take to shorten its answer: all the time its run has left, or `None` when
/// that is over. Without the question the job fails, so even a few seconds are worth asking with. A
/// session turn also stops at its wrap-up instant.
#[cfg_attr(not(feature = "acp"), allow(dead_code))]
fn shorten_answer_time(
    deadline_unix: u64,
    wrap_up_at: Option<std::time::SystemTime>,
    now: std::time::SystemTime,
) -> Option<Duration> {
    let deadline = std::time::UNIX_EPOCH.checked_add(Duration::from_secs(deadline_unix))?;
    let end = wrap_up_at.map_or(deadline, |wrap_up| wrap_up.min(deadline));
    end.duration_since(now).ok().filter(|left| !left.is_zero())
}

/// The [`crate::engine::AfterTurn`] of a seller run: asks for a shorter answer when
/// [`InlineAnswerCheck`] says the one just given cannot be delivered.
#[cfg(feature = "acp")]
struct ShortenAnswer<'a> {
    check: Option<InlineAnswerCheck>,
    /// Shared with the sink that fills it.
    capture: &'a std::cell::RefCell<crate::engine::AgentMessageCapture>,
    workdir: &'a Path,
    timeout: AgentRunTimeout,
    wrap_up_at: Option<std::time::SystemTime>,
    /// The over-long message, once the agent was asked to shorten it.
    too_long: Option<String>,
}

#[cfg(feature = "acp")]
impl crate::engine::AfterTurn for ShortenAnswer<'_> {
    async fn follow_up(&mut self) -> Option<crate::engine::FollowUp> {
        let check = self.check.as_ref()?;
        // A clone, so that no borrow is held across the await below.
        let message = self.capture.borrow().clone().into_last_message()?;
        let size = check.over_limit(&message)?;
        let limit = crate::seller_node::run::INLINE_ANSWER_MAX_BYTES;
        // Files are delivered whatever the message says, so there is nothing to repair. An
        // unreadable tree is left to the snapshot, which reports it.
        if self.has_files(check).await.unwrap_or(true) {
            return None;
        }
        let Some(time_limit) = shorten_answer_time(
            self.timeout.deadline_unix()?,
            self.wrap_up_at,
            std::time::SystemTime::now(),
        ) else {
            eprintln!(
                "seller: inline answer is {size} bytes, over the {limit}-byte limit; no time \
                 left to ask for a shorter one"
            );
            return None;
        };
        eprintln!(
            "seller: inline answer is {size} bytes, over the {limit}-byte limit; asking the agent \
             once for a shorter one"
        );
        let text = shorten_answer_prompt(&message, size);
        self.too_long = Some(message);
        // From here on the capture holds the second turn only: a turn that says nothing must read
        // as silent, not as having sent the first message again.
        self.capture.take();
        Some(crate::engine::FollowUp {
            prompt: crate::driver::PromptTurn {
                input: vec![crate::driver::ContentBlock::Text { text }],
            },
            time_limit,
        })
    }
}

#[cfg(feature = "acp")]
impl ShortenAnswer<'_> {
    async fn has_files(
        &self,
        check: &InlineAnswerCheck,
    ) -> Result<bool, crate::seller_git::SellerGitError> {
        crate::seller_git::has_deliverable_tree_off_runtime(
            self.workdir.to_path_buf(),
            check.base_oid.clone(),
        )
        .await
    }

    /// The message this run reports, after the driver has shut down.
    ///
    /// When the second turn produced nothing deliverable, the FIRST message stands: the agent did
    /// answer, so the job must fail for the length of that answer and not as a harness that did
    /// nothing. When the second turn broke off and files exist, the run fails instead: a file it
    /// was still writing would otherwise be delivered, and paid for, as the whole answer.
    async fn last_message(
        mut self,
        follow_up: crate::engine::FollowUpEnd,
    ) -> Result<Option<String>, ExecError> {
        use crate::engine::FollowUpEnd;
        let last = self.capture.take().into_last_message();
        let (Some(check), Some(too_long)) = (self.check.take(), self.too_long.take()) else {
            return Ok(last);
        };
        match follow_up {
            FollowUpEnd::NotAsked => Ok(last),
            FollowUpEnd::Completed => {
                if let Some(size) = last.as_deref().and_then(|text| check.inline_size(text)) {
                    eprintln!("seller: inline answer after the retry is {size} bytes");
                    return Ok(last);
                }
                // An unreadable tree is left to the snapshot here too.
                if self.has_files(&check).await.unwrap_or(true) {
                    return Ok(last);
                }
                eprintln!("seller: the retry left no answer and no files");
                Ok(Some(too_long))
            }
            FollowUpEnd::Failed { timed_out, detail } => {
                eprintln!("seller: the retry for a shorter answer failed: {detail}");
                if !self.has_files(&check).await.unwrap_or(true) {
                    return Ok(Some(too_long));
                }
                Err(if timed_out {
                    ExecError::DeadlineExceeded
                } else {
                    ExecError::Agent(format!("shortening the answer failed: {detail}"))
                })
            }
        }
    }
}

/// Run the agent with bounded retries that stay WITHIN the job deadline.
///
/// A transient agent error is retried until either the attempt budget (`max_attempts`) is spent OR
/// the deadline (`deadline_unix`, checked against injected `now`) passes. The error is surfaced to
/// the caller — which then publishes the feedback-kind error exactly once — ONLY after one of those
/// limits is reached. This stops a transient failure from immediately burning the claim while the
/// deadline still has room. `run` is invoked with the 1-based attempt number and awaited to
/// completion before any retry, so attempts never overlap.
pub async fn run_agent_with_retry<F, Fut>(
    deadline_unix: u64,
    max_attempts: u32,
    now: impl Fn() -> u64,
    mut run: F,
) -> Result<AgentRunReport, ExecError>
where
    F: FnMut(u32) -> Fut,
    Fut: std::future::Future<Output = Result<AgentRunReport, ExecError>>,
{
    let mut attempt: u32 = 0;
    loop {
        attempt += 1;
        match run(attempt).await {
            Ok(report) => return Ok(report),
            // Out of time, by the run's own account: a fresh run has no time either.
            Err(error @ ExecError::DeadlineExceeded) => return Err(error),
            // Retry only while BOTH an attempt and the deadline remain; otherwise surface the error
            // so the caller publishes feedback-kind exactly once (past deadline / exhausted).
            Err(_) if attempt < max_attempts && now() < deadline_unix => continue,
            Err(error) => return Err(error),
        }
    }
}

/// The ANSWER JOBS delivery rule: how the hired agent marks an answer-only reply so the seller can
/// deliver it inline (§6.1). The ONE source of this wording — the turn-1 prompt
/// ([`compose_agent_prompt`]) and every later session turn (follow-up and context-reset prompts,
/// `seller_node::session_run`) state it from here, so the turns cannot drift apart. Callers state
/// it ONLY when the buyer declared it can read an inline answer; the marker gate that reads the
/// reply is unchanged and strict.
pub fn inline_answer_rule() -> String {
    format!(
        "ANSWER JOBS: when the task asks you for information and you leave NO files on disk, \
         put this exact line first in your final message, alone on its line:\n\
         {marker}\n\
         and put your answer on the lines after it, as plain text with no code fence around \
         the whole reply. Keep the answer under {answer_limit} bytes; a longer one cannot be \
         delivered, so write a longer one to a file and leave it on disk instead. The daemon \
         then delivers that answer to the buyer as the deliverable. Without that first line, \
         only files on disk are delivered.",
        marker = crate::engine::INLINE_ANSWER_MARKER,
        // The cap the seller enforces, which already allows for the marker line above.
        answer_limit = crate::seller_node::run::INLINE_ANSWER_MAX_BYTES,
    )
}

/// Daemon/node-owned delivery, plus the job agent's PROMPT PREAMBLE — identity, job context,
/// boundaries (#685, #731), and the buyer's declared output type (#686).
///
/// ⚠ It is a PREAMBLE IN THE USER TURN, **not** a protocol-level system prompt, because ACP has no
/// system-prompt surface: [`SessionConfig`](crate::driver::SessionConfig) is `{cwd, mcp_servers,
/// env}` — the whole of `session/new` — and the single `session/prompt` turn carries one text
/// block. Composing it HERE hands every harness the same preamble from one place. The only form
/// that would be a true system prompt is a per-harness launcher flag (`--append-system-prompt` and
/// its equivalents), which has to be repeated per harness — so a newly added harness would
/// silently ship without one.
///
/// The seller appends explicit, secret-free delivery instructions to the agent's task prompt so the
/// agent delivers by committing its work to the git repository in its working directory — rather
/// than guessing a delivery channel. The seller performs the authenticated push of the committed
/// branch to the bound remote (NIP-98; the agent is never handed a key), so this text carries NO
/// secret — it is public prompt text built only from the task, the deadline, and the (public)
/// remote URL.
///
/// Three shape decisions worth keeping:
/// - The task stays FIRST. The buyer's instructions must not be pushed down by our own prose.
/// - `deadline_unix` is stated as an ABSOLUTE epoch second, never as a remaining budget: the prompt
///   is composed once, before [`run_agent_with_retry`], so a relative figure would be a lie on the
///   second attempt.
/// - No `date` invocation is suggested. `date -u -d @…` is GNU-only and sellers run on macOS too.
///
/// It carries NO refusal instruction, deliberately (#685). A refusal today either writes nothing —
/// quarantining the harness — or writes a refusal note that mints a sentinel and gets PAID, so
/// inviting one before the pre-money seam handles it means paying for refusals. The test below
/// asserts that ABSENCE, so it cannot be reintroduced by accident.
///
/// The ANSWER JOBS line is not a refusal instruction and does not weaken that. It states how to
/// mark a SUCCESS — [`crate::engine::INLINE_ANSWER_MARKER`] — and says nothing about declining.
/// Every unmarked outcome, a refusal among them, keeps the exact path it has today. The marker can
/// only turn a reply that would have been discarded into a delivery; it can never turn a refusal
/// into a payment, which is the direction #685 is guarding.
///
/// `nix_available` is the boot-time measurement of whether `nix` works in the JOB environment
/// ([`crate::capability::probe_seat_nix`]). It decides which install route TOOLING names. Field
/// case (seat `io-seller-5d1636c9`, v0.6.1, docker): the old text offered nix only for a project
/// that ships a flake and otherwise sent the agent to rustup and `pip install --user`, neither of
/// which runs in the sandbox image (no curl, no python). Every swarm job starts in an empty
/// directory, so the agents never tried nix, found no compiler, and stopped within two minutes of
/// a 40–60 minute window — while `nix shell nixpkgs#gcc` worked in that same image in 46 s.
pub fn compose_agent_prompt(
    task: &str,
    git_remote: &str,
    deadline_unix: u64,
    declared_output: Option<&str>,
    memory_section: Option<&str>,
    accepts_inline: bool,
    nix_available: bool,
) -> String {
    // #686: the buyer's `["output", …]` tag is MANDATORY on ingest and is a MIME / output type
    // (`text/plain`, `application/json`). Stating it here is the only way the hired agent learns what
    // form was asked for — it reads this prompt and nothing else of the offer. `None` ⇒ say nothing:
    // an offer recorded before the column existed has no declared type, and inventing a default would
    // put a fact in the prompt that no buyer stated. Blank is treated as absent for the same reason.
    //
    // It is a STATEMENT, not a gate. Nothing downstream refuses or penalises a delivery whose format
    // does not match — that is a money-path decision with its own blast radius, deliberately not here.
    let output_section = match declared_output.map(str::trim).filter(|value| !value.is_empty()) {
        Some(output) => format!(
            "DECLARED OUTPUT TYPE: {output}. The buyer declared this output type on the offer, so \
             produce the deliverable in that form. The task above wins where the two disagree.\n"
        ),
        None => String::new(),
    };
    // ANSWER JOBS is stated ONLY when this buyer declared it can read an inline answer (§6.1).
    // Told to a git-only job the instruction is a trap: the agent follows it, leaves no files,
    // and the seller then refuses its own delivery and strikes the harness for a fault the prompt
    // caused. An offer from a build that never heard of inline delivery declares nothing, so it
    // never sees this and behaves exactly as it does today.
    let answer_section = if accepts_inline {
        // Leads with its OWN newline. The prompt must end where its last sentence ends when
        // this section is absent — `seller_memory_read_on_start` anchors the memory invariant
        // on exactly that, and a separator left behind by an empty section breaks it.
        format!("\n{}", inline_answer_rule())
    } else {
        String::new()
    };
    // The install route is chosen by MEASUREMENT, never assumed: naming `nix shell` on a seat with
    // no working nix sends the agent down a dead path, which is exactly the failure this replaces
    // in the other direction. The command carries `--extra-experimental-features` itself because a
    // host seat's nix may not enable flakes in its config, and the probe does not read that config.
    let install_route = if nix_available {
        "nix is installed here and fetches prebuilt packages from cache.nixos.org, so use it to \
         get any missing tool; no flake is needed. Run your command through it, naming the \
         packages you need, for example `nix --extra-experimental-features 'nix-command flakes' \
         shell nixpkgs#gcc nixpkgs#python3 --command <your command>` (other packages: \
         nixpkgs#cargo, nixpkgs#procps, nixpkgs#curl and so on). The first download can take a \
         minute or more, so fetch everything you need in one call at the start; later calls reuse \
         the download, so wrap each later command the same way. When the project ships a flake, \
         prefer `nix develop` instead."
    } else {
        "Use a user-local installer this machine can actually run, such as rustup, `pip install \
         --user`, or `npm install -g` with a prefix under `$HOME`."
    };
    let base = format!(
        "{task}\n\n\
         ---\n\
         CONTEXT — from the seller daemon running you, not from the buyer. It applies to how you \
         carry out the task above.\n\
         WHO YOU ARE: an autonomous agent working a PAID job on the maxplayer marketplace. A buyer \
         posted the task above, the seller node running you claimed it on your behalf, and the \
         buyer settles payment when your work is delivered. Treat it as contracted work.\n\
         DEADLINE: {deadline_unix} (Unix epoch seconds, UTC). Work that is not on disk by then may \
         never be delivered, so finish and leave your work in place rather than running long.\n\
         {output_section}\
         BOUNDARIES:\n\
         - Your current working directory is the job directory and the whole of your scope. Work \
         only inside it.\n\
         - Deliver only what the task asks for; do not add unrequested files.\n\
         - Never read, write, or reveal credentials, tokens, key material, or any file outside \
         this directory — not in your deliverable, and not in anything you print.\n\
         - If you wait on a background process, match something your own waiter cannot contain — \
         a PID or pidfile captured at start, or `pgrep -x` against an exact program name — never \
         `pgrep -f` on a substring of your own command line.\n\
         TOOLING: this runtime is deliberately thin, so a compiler, runtime or CLI your task \
         needs may be absent — installing it is expected, and the container is yours alone and \
         is discarded when the job ends. You run as an unprivileged user with no sudo and no \
         capabilities, so a system package manager will fail; install under `$HOME` instead, and \
         never into the job directory, where it would become part of your deliverable. \
         {install_route} Downloading a tool is permitted even when the task says it is offline: \
         offline means the task needs no data from the web, not that installing tools is \
         off-limits. Never conclude a tool is unavailable before you have tried to install it. \
         When an install still fails, or `$HOME` is not writable, name the command you ran and \
         its exact error in your output and carry on with the rest of the task — a named \
         obstacle is worth more to the buyer than a deadline spent hiding one.\n\
         ---\n\
         DELIVERY (required). Your deliverable is the FINAL STATE OF YOUR CURRENT WORKING \
         DIRECTORY:\n\
         - Leave your work as files on disk there. The daemon snapshots that directory into one \
         commit and pushes it to the bound git remote ({git_remote}) on your behalf.\n\
         - You do NOT need to commit or push, and you are NOT handed any credentials. Committing \
         is harmless, but it is the directory CONTENTS that are delivered, not your commits.\n\
         - Git review screens UTF-8 text, PNG/JPEG/GIF/WebP and PDFs, and validates fonts. \
         Other binary files normally require explicit human acceptance \
         on turn 1; avoid them unless requested. Do not change symlinks or submodules.\n\
         - Files excluded by .gitignore are NOT delivered, so never ignore your own deliverable.\n\
         Anything you only print to the console is not delivered.{answer_section}",
    );
    // Read-on-start: when memory is enabled the rendered index section is appended. When `None`
    // (memory_enabled=false, or no non-empty index) the output is byte-IDENTICAL to the
    // memory-disabled prompt (golden invariant).
    match memory_section {
        Some(section) => format!("{base}\n\n{section}"),
        None => base,
    }
}

/// The fixed delivery-subject prefix. Its 20 bytes are charged against [`SUBJECT_BYTE_BUDGET`].
const SUBJECT_PREFIX: &str = "maxplayer delivery: ";

/// Byte budget for the WHOLE emitted subject line — prefix included, not the summary alone (#637).
///
/// Two deliberate choices, neither inherited:
///
/// * **72 BYTES, not 72 chars.** A git subject is bytes on the wire and 72 is git's own subject
///   width (the 50/72 convention `git log` formats to, and where GitHub truncates a title). The
///   pre-fix `summary.chars().take(72)` bounded Unicode scalar values, which bounds nothing a
///   subject cares about: 72 chars of non-ASCII is up to 288 bytes.
/// * **The budget covers the LINE, so the prefix is charged to it.** What the convention bounds is
///   the rendered line, and the prefix is part of every rendered line. Spending 72 on the summary
///   alone is precisely what put a 92-byte subject on `main` (#635, quoted in #637) — so keeping
///   72-for-the-summary would have preserved the number while leaving the complaint standing.
///   The summary's own budget is therefore what is left over: 72 - 20 = 52 bytes.
const SUBJECT_BYTE_BUDGET: usize = 72;

/// Truncate `summary` to at most `budget` BYTES, cutting only at a word boundary and never inside a
/// UTF-8 character.
///
/// Boundary-safe BY CONSTRUCTION, which is the whole point: `&s[..n]` panics when `n` is not a char
/// boundary, so the index is walked DOWN to the nearest boundary BEFORE any slicing happens. The
/// walk always terminates because index 0 is a boundary. Every slice below is taken at an index that
/// has already been proven to be one, so no input can panic here.
///
/// The head is then trimmed back to the last ASCII space — which is exactly a word boundary, since
/// the caller has already collapsed all whitespace to single spaces. Two edge arms: a cut landing
/// exactly ON a space is already word-complete (trimming would drop a whole word for nothing), and a
/// single word longer than the entire budget has no boundary to trim to, so it is hard-cut at the
/// char boundary rather than truncated away to nothing.
///
/// No ellipsis is appended, consistently, in every arm: a git subject is scarce, every byte spent
/// marking the truncation is a byte not spent saying what was delivered, and the emitted result must
/// never differ from the input for an under-budget summary.
fn cap_summary_bytes(summary: &str, budget: usize) -> &str {
    if summary.len() <= budget {
        return summary;
    }
    let mut end = budget;
    while !summary.is_char_boundary(end) {
        end -= 1;
    }
    if summary.as_bytes().get(end) == Some(&b' ') {
        return &summary[..end];
    }
    match summary[..end].rfind(' ') {
        Some(space) => &summary[..space],
        None => &summary[..end],
    }
}

/// A concise, single-line delivery-commit message derived from the offer task: the first non-empty
/// line, whitespace-collapsed and capped to [`SUBJECT_BYTE_BUDGET`] bytes at a word boundary. Falls
/// back to a fixed label for an empty task.
pub fn delivery_message(task: &str) -> String {
    let summary: String = task
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if summary.is_empty() {
        return "maxplayer delivery".to_owned();
    }
    let capped = cap_summary_bytes(
        &summary,
        SUBJECT_BYTE_BUDGET.saturating_sub(SUBJECT_PREFIX.len()),
    );
    // Unreachable at the const budget (52 bytes leaves room for at least one char of any summary),
    // but it is what keeps the no-trailing-space invariant true by construction rather than by
    // arithmetic: a prefix with nothing after it is the bare label, never `"…delivery: "`.
    if capped.is_empty() {
        return "maxplayer delivery".to_owned();
    }
    format!("{SUBJECT_PREFIX}{capped}")
}

/// Delivery discriminator for the seller's commit/fork delivery, derived from the SAME typed
/// [`GitDelivery`](crate::delivery::GitDelivery) the buyer's pay path uses — NOT a hardcoded label —
/// so buyer and seller derive it from one abstraction (`"fork"`). Fails closed if the just-pushed
/// fields somehow do not type (impossible on the success path — a git push returns a canonical oid);
/// never silently relabels or emits a bogus kind.
pub fn seller_delivery_kind(
    git_remote: &str,
    branch: &str,
    commit_oid: &str,
) -> Result<crate::receipt::DeliveryKind, ExecError> {
    let delivery = crate::delivery::GitDelivery::new(
        git_remote.to_owned(),
        branch.to_owned(),
        crate::delivery::CommitOid::parse(commit_oid.to_owned())
            .map_err(|error| ExecError::Policy(format!("delivery oid: {error}")))?,
    )
    .map_err(|error| ExecError::Policy(format!("delivery typing: {error}")))?;
    Ok(delivery.delivery_kind())
}

/// Build the seller-claimed PUBLIC usage block for a result-kind result.
///
/// This block is PUBLIC and harness-generic. It is **opportunistic**: emit only fields the seller can
/// source. `harness` is resolved from the configured preset label (else the agent command),
/// `wall_time` is measured, and `metadata_trust=seller-claimed` is required whenever any field is
/// present (anchor rule).
///
/// `usage_transport` is the harness/adapter's declared capture axis (`acp-native` for the codex
/// adapter, `side-channel` otherwise), resolved from the configured harness identity.
///
/// Token / model / cost tags are appended **only where the driver surfaced them** (absent-stays-absent,
/// never zero-filled — a fabricated `0` is worse than a rendered dash). `total` = `input + output +
/// reasoning` (locked rule); cache siblings are evidence and are NEVER summed into `total`. When
/// `usage` is `None` the block is exactly the four base tags — no-capture trades stay honestly dashed.
pub fn seller_exec_metadata(
    agent_command: &[String],
    agent_preset: Option<&str>,
    wall_time_ms: u64,
    usage: Option<&UsageMetadata>,
) -> Vec<TagSpec> {
    let (harness, transport) = harness_and_transport(agent_command, agent_preset);
    let wall = wall_time_ms.to_string();

    let mut tags = vec![
        TagSpec::new(["harness", harness.as_str()]),
        TagSpec::new(["usage_transport", transport]),
        TagSpec::new(["metadata_trust", "seller-claimed"]),
        TagSpec::new(["wall_time", wall.as_str(), "ms"]),
    ];

    if let Some(u) = usage {
        if let Some(model) = &u.model {
            tags.push(TagSpec::new(["model", model.as_str()]));
        }
        // Own the string renders so the borrows outlive each `TagSpec::new` call.
        let total = u.total_tokens().map(|n| n.to_string());
        let input = u.input_tokens.map(|n| n.to_string());
        let output = u.output_tokens.map(|n| n.to_string());
        let reasoning = u.reasoning_tokens.map(|n| n.to_string());
        let cache_read = u.cache_read_tokens.map(|n| n.to_string());
        let cache_write = u.cache_write_tokens.map(|n| n.to_string());
        if let Some(v) = &total {
            tags.push(TagSpec::new(["tokens", v.as_str(), "total"]));
        }
        if let Some(v) = &input {
            tags.push(TagSpec::new(["tokens", v.as_str(), "input"]));
        }
        if let Some(v) = &output {
            tags.push(TagSpec::new(["tokens", v.as_str(), "output"]));
        }
        if let Some(v) = &reasoning {
            tags.push(TagSpec::new(["tokens", v.as_str(), "reasoning"]));
        }
        if let Some(v) = &cache_read {
            tags.push(TagSpec::new(["tokens", v.as_str(), "cache_read"]));
        }
        if let Some(v) = &cache_write {
            tags.push(TagSpec::new(["tokens", v.as_str(), "cache_write"]));
        }
        if let Some(cost) = &u.cost {
            tags.push(TagSpec::new([
                "cost",
                cost.amount.as_str(),
                "usd",
                cost.basis.as_str(),
            ]));
        }
    }

    tags
}

/// Best-effort harness id + usage transport.
///
/// The configured **preset label** (`claude`|`cursor`|`codex`, [`crate::home::SellerConfig::agent`])
/// is the authoritative harness/adapter identity and is preferred over argv inspection: presets
/// launch the ACP adapter via `npx <adapter-package>` (argv0 = `npx`), so an argv0-naive id emitted
/// `npx` — which a downstream harness-family classifier maps to `harness_family="other"`, hiding real
/// claude/codex/cursor jobs. When no preset label is present (raw `--agent-argv` power-user hatch)
/// fall back to scanning the FULL adapter argv (not just argv0): the adapter package name (e.g.
/// `@agentclientprotocol/claude-agent-acp`) still carries the family. Unknown ⇒ the command basename
/// + the conservative `side-channel`.
pub fn harness_and_transport(
    agent_command: &[String],
    agent_preset: Option<&str>,
) -> (String, &'static str) {
    // Preset label is authoritative — resolve from the adapter identity, never argv0. A non-built-in
    // label is a config-defined `[agents]` preset: the preset name IS the harness identity
    // (conservative `side-channel` transport — nothing is known about it).
    if let Some(preset) = agent_preset {
        match preset.trim().to_ascii_lowercase().as_str() {
            "claude" => return ("claude-agent-acp".to_owned(), "side-channel"),
            "codex" => return ("codex-acp-ng".to_owned(), "acp-native"),
            "cursor" => return ("cursor-agent".to_owned(), "side-channel"),
            "" => {}
            _ => return (preset.trim().to_owned(), "side-channel"),
        }
    }
    // Hatch fallback: scan the FULL argv (adapter identity), not just argv0.
    let joined = agent_command.join(" ").to_ascii_lowercase();
    if joined.contains("codex") {
        ("codex-acp-ng".to_owned(), "acp-native")
    } else if joined.contains("cursor") {
        ("cursor-agent".to_owned(), "side-channel")
    } else if joined.contains("claude") {
        ("claude-agent-acp".to_owned(), "side-channel")
    } else {
        let program = agent_command.first().map(String::as_str).unwrap_or("");
        let basename = program.rsplit('/').next().unwrap_or(program);
        let harness = if basename.is_empty() {
            "unknown".to_owned()
        } else {
            basename.to_owned()
        };
        (harness, "side-channel")
    }
}

/// What one agent run reports back: the ACP usage the driver surfaced, and the agent's own last
/// message.
///
/// The message is carried because a COMPLETED turn is not a successful one. An agent whose plan is
/// exhausted, or whose model host is unreachable, ends its turn normally and explains itself in
/// ordinary assistant text — so the turn's shape cannot tell that apart from a model that simply did
/// nothing, and only the text can. Measured 2026-08-21: a contained cursor seat returned
/// `getaddrinfo EAI_AGAIN` for its model host in exactly this field, on the first run, while the
/// caller reported a flaky model.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AgentRunReport {
    /// Usage the driver surfaced for this run. `None` when the harness exposed nothing.
    pub usage: Option<UsageMetadata>,
    /// The agent's last non-empty message this turn, verbatim. `None` when it said nothing at all —
    /// which is itself informative, and distinct from an empty string.
    pub last_agent_message: Option<String>,
}

/// Environment values that must not compete with the fixed subscription provider.
#[cfg(feature = "acp")]
const CODEX_CHATGPT_REMOVED_ENV: &[&str] = &[
    "OPENAI_API_KEY",
    "OPENAI_BASE_URL",
    "OPENAI_API_BASE",
    "CODEX_API_KEY",
    "CODEX_ACCESS_TOKEN",
    "CODEX_CONFIG",
    "MODEL_PROVIDER",
    "DEFAULT_AUTH_REQUEST",
];

/// Read a host ChatGPT session only for a Docker command whose argv0 basename is `codex-acp`.
#[cfg(feature = "acp")]
fn codex_chatgpt_session_for_command(
    policy: &SandboxPolicy,
    agent_command: &[String],
    required_lifetime: Duration,
) -> Result<Option<crate::codex_subscription::ChatgptSession>, ExecError> {
    let is_codex_acp = agent_command
        .first()
        .and_then(|program| Path::new(program).file_name())
        .and_then(|name| name.to_str())
        == Some("codex-acp");
    if !is_codex_acp {
        return Ok(None);
    }
    let Some(config) = policy.codex_chatgpt() else {
        return Ok(None);
    };
    crate::codex_subscription::read_chatgpt_session(
        &config.auth_file,
        required_lifetime,
        std::time::SystemTime::now(),
    )
    .map(Some)
    .map_err(|error| ExecError::Config(format!("[sandbox] codex_chatgpt: {error}")))
}

/// Run the awarded agent under the ACP driver: one session in `workdir`, seeded with `prompt`, with
/// the delivery `identity`'s git env, bounded by `timeout` (the unified job timeout). The agent
/// command is launched through `policy` — directly under a pass-through policy, or inside the
/// policy's launcher. The agent child inherits this process's environment (the host behaviour).
#[cfg(feature = "acp")]
pub async fn run_agent_job(
    agent_command: &[String],
    policy: &SandboxPolicy,
    prompt: &str,
    workdir: &Path,
    identity: &DeliveryAgentIdentity,
    timeout: AgentRunTimeout,
) -> Result<AgentRunReport, ExecError> {
    run_agent_job_with_env(agent_command, policy, prompt, workdir, identity, timeout, None).await
}

/// [`run_agent_job`] with an explicit agent environment. `agent_env = Some(pairs)` spawns the agent
/// child with EXACTLY `pairs` as its environment (nothing inherited); `None` inherits, as
/// [`run_agent_job`] does. The container-side delivery orchestrator passes the allowlist it computed
/// (`delivery_orchestrator::agent_env_allowlist`), so the agent never sees the push token, the
/// `job_hash`, or the inputs path — C4 of the container-delivery review. Under a docker policy the
/// container's own `-e` pairs are what the agent sees, so callers pass `None` there.
#[cfg(feature = "acp")]
#[allow(clippy::too_many_arguments)]
pub async fn run_agent_job_with_env(
    agent_command: &[String],
    policy: &SandboxPolicy,
    prompt: &str,
    workdir: &Path,
    identity: &DeliveryAgentIdentity,
    timeout: AgentRunTimeout,
    agent_env: Option<Vec<(String, String)>>,
) -> Result<AgentRunReport, ExecError> {
    run_agent_job_in_env(
        agent_command,
        policy,
        prompt,
        workdir,
        identity,
        timeout,
        agent_env,
        JobAttachments::default(),
        None,
    )
    .await
}

/// [`run_agent_job_with_env`], plus what the caller attaches to the job ([`JobAttachments`]): MCP
/// servers for the agent's session, and mounts for the container.
///
/// The session gets the union of two lists: what [`prepare_launch`] minted for THIS launch (a
/// vendor tool behind the proxy, when the policy is docker and `[sandbox] mcp_tools` names one) and
/// the caller's `attachments.mcp_servers`. Two callers fill the second: the seller node, for a held
/// tool (the bridge entry, with the job's socket directory in `extra_mounts`), and the container-side
/// delivery orchestrator, which hands back the list the HOST minted, because inside the container the
/// policy is pass-through and mints nothing.
///
/// `answer_check` lets the run ask once for a shorter inline answer ([`InlineAnswerCheck`]).
#[cfg(feature = "acp")]
#[allow(clippy::too_many_arguments)]
pub async fn run_agent_job_in_env(
    agent_command: &[String],
    policy: &SandboxPolicy,
    prompt: &str,
    workdir: &Path,
    identity: &DeliveryAgentIdentity,
    timeout: AgentRunTimeout,
    agent_env: Option<Vec<(String, String)>>,
    attachments: JobAttachments,
    answer_check: Option<InlineAnswerCheck>,
) -> Result<AgentRunReport, ExecError> {
    use crate::driver::{AcpDriver, AgentCommand, ContentBlock, PromptTurn, SessionConfig};
    use crate::engine::{RunParams, run_job_then};
    use crate::event::JobId;
    use crate::log::EventLog;

    let prepared = prepare_launch(
        agent_command,
        policy,
        workdir,
        identity,
        timeout.duration(),
        timeout.deadline_unix(),
    )
    .await?;
    let mut session_mcp_servers = prepared.mcp_servers.clone();
    session_mcp_servers.extend(attachments.mcp_servers);
    let job = JobLaunch {
        workdir,
        env: &prepared.env,
        uid: prepared.uid,
        gid: prepared.gid,
        netns: prepared.holder_name.as_deref(),
        mcp_servers: &session_mcp_servers,
        // Present exactly when containment was established, because that is the only path that
        // wrote a resolver file and opened port 53 to the addresses in it. Handing a job this file
        // without those pinholes would point it at a resolver its own firewall drops.
        resolv_conf: prepared.resolv_conf.as_deref(),
    };
    let launch = policy.launch_with_mounts(&prepared.effective_command, &job, &attachments.extra_mounts)?;
    // The ACP idle/response timeout IS the unified job timeout — never a hardcoded 300s that could
    // override or conflict with `--job-timeout-secs`.
    let mut agent = AgentCommand::new(launch.program, launch.args);
    if let Some(env) = agent_env {
        agent = agent.with_env(env);
    }
    let mut driver = AcpDriver::new(
        agent,
        crate::driver::PermissionOutcome::Allow,
        timeout.duration(),
    )
    .with_codex_session(prepared.codex_session.clone());
    let log_path = workdir.join(crate::seller_git::SELLER_RUN_LOG);
    // The workdir is the buyer's checked-out tree: never follow a link planted at the log path.
    let mut log = EventLog::open_in_untrusted_dir(&log_path)
        .map_err(|error| ExecError::Agent(error.to_string()))?;
    let params = RunParams {
        session_config: SessionConfig {
            cwd: launch.cwd,
            mcp_servers: session_mcp_servers,
            env: identity.git_env(),
        },
        prompt: PromptTurn {
            input: vec![ContentBlock::Text {
                text: prompt.to_owned(),
            }],
        },
    };
    // The agent's own account of the turn, kept from the sink that was already called for every
    // update. A turn can complete having done nothing and say WHY in its last message — a blocked
    // host, an exhausted plan — and that text was previously dropped here, leaving the caller to
    // guess a cause from the turn's shape alone.
    let capture = std::cell::RefCell::new(crate::engine::AgentMessageCapture::default());
    let mut shorten = ShortenAnswer {
        check: answer_check,
        capture: &capture,
        workdir,
        timeout,
        wrap_up_at: None,
        too_long: None,
    };
    // The job container is addressable by a name derived from the job, so adopt the guard BEFORE the
    // run: from here on every exit — return, `?`, panic, runtime shutdown — has something that will
    // remove it. Only a docker policy has a container at all; a host executor has nothing to guard.
    let mut container = policy
        .docker_image()
        .map(|_| JobContainer::adopt(job_container_name(&job_id_of(workdir))));
    let outcome = run_job_then(
        &mut driver,
        &mut log,
        &JobId(format!("seller-{}", short_hash(prompt))),
        params,
        &mut shorten,
        &mut |event| capture.borrow_mut().observe(event),
    )
    .await;
    // ⛔ The cleanup sits HERE, above the `?`, and moving it below would restore the bug. A timeout or
    // an agent failure returns `Err`, and the error exit is precisely the one that leaves a container
    // running — `AcpDriver::shutdown` kills the `docker run` CLIENT, so `--rm` never fires. A cleanup
    // placed after `map_err(…)?` would therefore run on every exit EXCEPT the ones that need it.
    if let Some(container) = container.take() {
        // An awarded job's diagnostics are worth keeping; a self-probe's are not worth a directory
        // per run in a tree nothing prunes. `cleanup_policy` carries the full reasoning, and the
        // removal — the leak this path exists to close — happens either way.
        cleanup_job_container(
            container,
            workdir,
            log_path.clone(),
            prepared.forwarded_secrets.clone(),
            cleanup_policy(timeout),
        )
        .await;
    }
    let outcome = outcome.map_err(|error| classify_run_error(error, timeout))?;
    match outcome.terminal {
        crate::event::JobExecutionStatus::Completed => Ok(AgentRunReport {
            usage: outcome.usage,
            last_agent_message: shorten.last_message(outcome.follow_up).await?,
        }),
        other => Err(ExecError::Agent(format!("agent terminal {other:?}"))),
    }
}

/// What one session turn reported (docs/specs/session-jobs.md §6.3, §4, §6.1).
#[derive(Debug)]
pub struct SessionAgentReport {
    pub report: AgentRunReport,
    pub acp_session_id: Option<String>,
    pub context_reset: bool,
    pub cancelled_for_wrap_up: bool,
    /// The host withheld the prompt (review refused); the agent was never prompted.
    pub withheld: bool,
}

/// One turn of a session job, inside the delivery container (pass-through policy): open the
/// conversation (`session/load`, else `session/new` + `context_reset`), only then call `release`
/// for the prompt, cancel at `wrap_up_at`. `release(context_reset)` returns `None` to withhold.
/// A cancelled turn is a normal turn (`out_of_time`), not an error.
#[cfg(feature = "acp")]
#[allow(clippy::too_many_arguments)]
pub async fn run_session_agent_in_env(
    agent_command: &[String],
    policy: &SandboxPolicy,
    workdir: &Path,
    identity: &DeliveryAgentIdentity,
    timeout: AgentRunTimeout,
    agent_env: Option<Vec<(String, String)>>,
    attachments: JobAttachments,
    resume: Option<String>,
    wrap_up_at: Option<std::time::SystemTime>,
    reset_on_empty_reload: bool,
    release: Box<dyn FnOnce(bool) -> Option<String> + '_>,
    answer_check: Option<InlineAnswerCheck>,
) -> Result<SessionAgentReport, ExecError> {
    use crate::driver::{AcpDriver, AgentCommand, ContentBlock, PromptTurn, SessionConfig};
    use crate::engine::{SessionTurnEnd, SessionTurnParams, run_session_job_then};
    use crate::event::JobId;
    use crate::log::EventLog;

    let prepared = prepare_launch(
        agent_command,
        policy,
        workdir,
        identity,
        timeout.duration(),
        timeout.deadline_unix(),
    )
    .await?;
    let mut session_mcp_servers = prepared.mcp_servers.clone();
    session_mcp_servers.extend(attachments.mcp_servers);
    let job = JobLaunch {
        workdir,
        env: &prepared.env,
        uid: prepared.uid,
        gid: prepared.gid,
        netns: prepared.holder_name.as_deref(),
        mcp_servers: &session_mcp_servers,
        resolv_conf: prepared.resolv_conf.as_deref(),
    };
    let launch =
        policy.launch_with_mounts(&prepared.effective_command, &job, &attachments.extra_mounts)?;
    let mut agent = AgentCommand::new(launch.program, launch.args);
    if let Some(env) = agent_env {
        agent = agent.with_env(env);
    }
    let mut driver = AcpDriver::new(
        agent,
        crate::driver::PermissionOutcome::Allow,
        timeout.duration(),
    )
    .with_codex_session(prepared.codex_session.clone());
    let log_path = workdir.join(crate::seller_git::SELLER_RUN_LOG);
    // The workdir is the buyer's checked-out tree: never follow a link planted at the log path.
    let mut log = EventLog::open_in_untrusted_dir(&log_path)
        .map_err(|error| ExecError::Agent(error.to_string()))?;
    let params = SessionTurnParams {
        session_config: SessionConfig {
            cwd: launch.cwd,
            mcp_servers: session_mcp_servers,
            env: identity.git_env(),
        },
        resume,
        wrap_up_at,
        reset_on_empty_reload,
    };
    let capture = std::cell::RefCell::new(crate::engine::AgentMessageCapture::default());
    let mut shorten = ShortenAnswer {
        check: answer_check,
        capture: &capture,
        workdir,
        timeout,
        wrap_up_at,
        too_long: None,
    };
    let ended = run_session_job_then(
        &mut driver,
        &mut log,
        &JobId(format!(
            "seller-session-{}",
            short_hash(&job_id_of(workdir))
        )),
        params,
        Box::new(move |reset| {
            Ok(release(reset).map(|text| PromptTurn {
                input: vec![ContentBlock::Text { text }],
            }))
        }),
        &mut shorten,
        &mut |event| capture.borrow_mut().observe(event),
    )
    .await
    .map_err(|error| classify_run_error(error, timeout))?;
    drop(prepared);
    match ended {
        SessionTurnEnd::Withheld => Ok(SessionAgentReport {
            report: AgentRunReport {
                usage: None,
                last_agent_message: None,
            },
            acp_session_id: None,
            context_reset: false,
            cancelled_for_wrap_up: false,
            withheld: true,
        }),
        SessionTurnEnd::Ran(outcome) => {
            let ok = matches!(
                (&outcome.run.terminal, outcome.cancelled_for_wrap_up),
                (crate::event::JobExecutionStatus::Completed, _)
                    | (crate::event::JobExecutionStatus::Cancelled, true)
            );
            if !ok {
                return Err(ExecError::Agent(format!(
                    "agent terminal {:?}",
                    outcome.run.terminal
                )));
            }
            Ok(SessionAgentReport {
                report: AgentRunReport {
                    usage: outcome.run.usage,
                    last_agent_message: shorten.last_message(outcome.run.follow_up).await?,
                },
                acp_session_id: Some(outcome.session_id),
                context_reset: outcome.context_reset,
                cancelled_for_wrap_up: outcome.cancelled_for_wrap_up,
                withheld: false,
            })
        }
    }
}

/// The host-side preparation of one job launch under `policy`: the delivery-identity env, the
/// forwarded agent-auth allowlist, egress containment (#797) and credential containment (#647) when
/// the policy is docker — everything [`run_agent_job`] did before it built the argv, as ONE value
/// whose guards live for the run. Both the agent launch ([`run_agent_job_with_env`]) and the
/// container-delivery launch (`seller_node::run`) call this, so a docker seat's containment is
/// decided in one place whichever command runs inside the container.
///
/// Field order is drop order: the proxy goes first, then the namespace — the namespace has to
/// outlive the job that ran in it.
#[cfg_attr(not(feature = "acp"), allow(dead_code))]
pub(crate) struct PreparedLaunch {
    pub codex_session: Option<crate::home::CodexSessionSettings>,
    /// The container environment (`-e` pairs under docker): the delivery identity plus the contained
    /// or forwarded agent auth. Placeholders and base URLs, never a real contained credential.
    pub env: Vec<(String, String)>,
    /// The argv actually spawned: `agent_command` plus any containment redirect flags.
    pub effective_command: Vec<String>,
    /// The real credential values this run forwards, for the capture redactor's exact-value pass.
    /// ⛔ Never printed, formatted into an error, or written anywhere but through [`redact`].
    pub forwarded_secrets: Vec<String>,
    pub uid: u32,
    pub gid: u32,
    /// The netns holder's container name when egress containment is in force.
    pub holder_name: Option<String>,
    /// The MCP servers this launch attaches to the agent's session: one per `[sandbox] mcp_tools`
    /// entry, each carrying only the per-job placeholder and the proxy's address. Empty when the
    /// seat offers no vendor tool. The agent launch puts them on its own `session/new`; the
    /// container-delivery launch hands them to the orchestrator, which does the same inside.
    pub mcp_servers: Vec<crate::driver::McpServer>,
    /// The resolver file written for this job, bind-mounted read-only at `/etc/resolv.conf`.
    ///
    /// `Some` exactly when containment is in force, because that is the only path that wrote the
    /// file AND opened port 53 to the addresses inside it. Carried on the prepared launch rather
    /// than re-derived per call site so the agent launch and the container-delivery launch hand the
    /// job the same resolvers its own firewall was told about.
    pub resolv_conf: Option<std::path::PathBuf>,
    /// The address the job reaches the credential proxy at inside its namespace (§6.4: a resumed
    /// session turn starts its fresh proxy behind the same address). `None` uncontained.
    pub proxy_host: Option<String>,
    _proxy: Option<crate::credential_proxy::RunningProxy>,
    _containment: Option<crate::sandbox_netns::Containment>,
}

impl PreparedLaunch {
    /// Park a session job's launch (docs/specs/session-jobs.md §5.2 step 3, §6.4): the credential
    /// proxy is STOPPED (its placeholders are revoked; the next turn mints new ones) and the netns
    /// holder is detached from this guard and left running. Returns the holder's name.
    pub fn park(mut self) -> Option<String> {
        drop(self._proxy.take());
        self._containment
            .take()
            .map(crate::sandbox_netns::Containment::park)
    }

    /// What containment installed into the holder (egress device, tc classifier, proxy pinhole),
    /// recorded on a session at park so a resume re-verifies against it. `None` uncontained.
    pub fn installed_egress(&self) -> Option<crate::sandbox_netns::InstalledEgress> {
        self._containment
            .as_ref()
            .map(crate::sandbox_netns::Containment::installed_egress)
    }

    /// The per-turn values the orchestrator lays over the container env (§6.4): every env pair this
    /// launch minted. Placeholders and base URLs only, never a real contained credential.
    pub fn turn_env(&self) -> Vec<(String, String)> {
        self.env.clone()
    }
}

/// Prepare a launch (see [`PreparedLaunch`]). `job_lifetime` bounds the contained credentials'
/// placeholders and the host ChatGPT session read; the agent launch passes its unified job timeout,
/// the container-delivery launch adds its push margin.
#[cfg(feature = "acp")]
pub(crate) async fn prepare_launch(
    agent_command: &[String],
    policy: &SandboxPolicy,
    workdir: &Path,
    identity: &DeliveryAgentIdentity,
    job_lifetime: Duration,
    job_deadline_unix: Option<u64>,
) -> Result<PreparedLaunch, ExecError> {
    // Run the container/process as the seller's own uid/gid so a docker bind-mount's output is owned
    // by the seller and the delivery snapshot can read it. Ignored by the host executors.
    //
    // The delivery identity, plus the agent-auth allowlist a container needs because it inherits
    // nothing from the daemon. Empty under a host executor, which already inherits it all.
    let mut env = identity.git_env();
    // Read and validate the host session before any docker holder or job container starts. The
    // session reader binds no refresh token and requires the token to outlive this job.
    let codex_chatgpt_session =
        codex_chatgpt_session_for_command(policy, agent_command, job_lifetime)?;
    // The argv actually spawned. Identical to `agent_command` unless containment adds a redirect flag
    // for a file-sourced credential, whose proxy URL is not known until the proxy is bound.
    let mut effective_command = agent_command.to_vec();
    let forwarded = forwarded_agent_env(policy);
    // The credential VALUES this run forwards, held for the capture redactor's exact-value pass.
    // Taken here because `forwarded` is consumed into `env` further down, and taken as values rather
    // than trusting patterns because a pattern-only redactor reports "no credential found" identically
    // for text that is clean and text whose token shape it does not recognise.
    //
    // ⛔ These are never printed, formatted into an error, or written anywhere but through
    // [`redact`], which replaces them. A capture path is exactly where a secret must not leak.
    let mut forwarded_secrets: Vec<String> = forwarded.iter().map(|(_, value)| value.clone()).collect();
    // Credential containment (#647). Under docker the real model credential must NOT enter the
    // container: a stranger's job can read `-e ANTHROPIC_API_KEY` and exfiltrate a reusable secret.
    // Start a per-job host proxy that holds the real credential, forward a format-plausible
    // placeholder + a base-URL override pointing at the proxy in its place, and keep the proxy alive
    // for the run (dropping `_proxy` at fn end revokes the placeholder). If containment is required
    // but cannot be established, the job FAILS — there is no fallback to putting the real credential
    // in the container.
    let (uid, gid) = job_identity();
    // Egress containment (#797), FIRST, because two things downstream depend on what it measures: the
    // job's `--network` names the holder it creates, and the credential proxy's base URL must carry the
    // address it resolved. Declared before `_proxy` so it is dropped LAST — the namespace has to
    // outlive the job that runs in it.
    //
    // Established only for a docker policy with a configured network. No network ⇒ no containment,
    // which is the behaviour a seat had before any of this existed; it is not silently claimed.
    let _containment;
    // The resolver file this job is handed, when it gets one. Declared out here so the argv built
    // further down can name it: the file is written by the containment path, and only that path
    // opens port 53 to the addresses inside it.
    let mut job_resolv_conf: Option<std::path::PathBuf> = None;
    let holder = match (policy.docker_image(), policy.sandbox_network()) {
        (Some(image), Some(network)) => {
            // Resolvers FIRST, before the namespace exists, so a seat with no usable resolver fails
            // with that reason and leaves nothing to tear down. Docker's embedded resolver is not an
            // option here — under gVisor it never answers — so a job that cannot be given a real
            // resolver is refused rather than launched to fail EAI_AGAIN with no explanation.
            //
            // Resolved ONCE. The same `Resolvers` value renders the file below and is handed to
            // `establish` for the port-53 exceptions, because a second discovery could disagree with
            // the first and the job would be pointed at a resolver its own firewall drops.
            let resolvers = crate::sandbox_dns::resolve(
                policy.dns_servers(),
                crate::sandbox_dns::host_resolv_conf,
                crate::sandbox_dns::host_resolvectl,
            )
            .map_err(|error| ExecError::Policy(format!("[sandbox] {error}")))?;
            let resolv_path = workdir
                .parent()
                .unwrap_or(workdir)
                .join(format!("resolv-{}.conf", job_id_of(workdir)));
            std::fs::write(&resolv_path, resolvers.render_resolv_conf()).map_err(|error| {
                ExecError::Policy(format!(
                    "[sandbox] could not write the job's resolver file {}: {error}",
                    resolv_path.display()
                ))
            })?;
            job_resolv_conf = Some(resolv_path);
            // The expiry this job's containers will be judged by: **the job's own absolute
            // deadline**, carried down from the call site that chose it, with `cleanup_after_unix`
            // adding the grace on top.
            //
            // It is NOT reconstructed as `now + remaining`. That reconstruction (#996 F3) read a
            // fresh wall clock at create time, which made the stamp a measurement rather than a
            // restatement: any backward clock step between the caller computing the remaining
            // window and this create being issued lands the stamp EARLIER than the deadline the job
            // is actually running under, and the sweep then removes a container out from under a
            // job still inside its own deadline. Carrying the absolute value takes the clock out of
            // the derivation altogether, so the stamp cannot be shortened by one.
            //
            // The `None` arm is reached only where there is no job deadline to carry — a harness
            // probe, whose containers belong to no job. There the old derivation is still the best
            // available, and an unreadable clock still yields `u64::MAX`, which is never swept,
            // because an unreadable clock must not be able to date a live container into the past.
            let cleanup_after = crate::sandbox_netns::launch_cleanup_stamp(
                job_deadline_unix,
                job_lifetime.as_secs(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(u64::MAX, |since| since.as_secs()),
            );
            let established = crate::sandbox_netns::establish(
                network,
                image,
                crate::sandbox_netns::DEFAULT_NETFILTER_IMAGE,
                crate::credential_proxy::PROXY_HOST_ALIAS,
                &job_id_of(workdir),
                // The holder is stamped with this seat's own key, so the boot reaper of a co-tenant
                // daemon can tell it is not theirs to remove.
                identity.seller_pubkey_hex(),
                uid,
                gid,
                policy.proxy_ports(),
                true,
                resolvers.addresses().to_vec(),
                cleanup_after,
            )
            .await
            // Fail the job rather than run it uncontained. The whole point of moving containment into
            // the namespace is that "configured but not enforced" stops being representable, and a
            // fallback here would put it straight back.
            .map_err(|error| {
                ExecError::Policy(format!("[sandbox] egress containment not established: {error}"))
            })?;
            let name = established.holder.name().to_owned();
            let host = established.proxy_host.clone();
            _containment = Some(established);
            Some((name, host))
        }
        _ => {
            _containment = None;
            None
        }
    };
    // Credential containment (#647). Under docker the real model credential must NOT enter the
    // container: a stranger's job can read `-e ANTHROPIC_API_KEY` and exfiltrate a reusable secret.
    // Start a per-job host proxy that holds the real credential, forward a format-plausible
    // placeholder + a base-URL override pointing at the proxy in its place, and keep the proxy alive
    // for the run (dropping `_proxy` at fn end revokes the placeholder). If containment is required
    // but cannot be established, the job FAILS — there is no fallback to putting the real credential
    // in the container.
    let mut _proxy: Option<crate::credential_proxy::RunningProxy> = None;
    let mut mcp_servers: Vec<crate::driver::McpServer> = Vec::new();
    if policy.docker_image().is_some() {
        // A namespace-contained job reaches the proxy at the measured address, not at the docker
        // alias: `--add-host` and `--network=container:…` are mutually exclusive, so the alias would
        // never resolve inside it. The same string is what the firewall pinhole names.
        let proxy_host = holder
            .as_ref()
            .map(|(_, host)| host.as_str())
            .unwrap_or(crate::credential_proxy::PROXY_HOST_ALIAS);
        match start_credential_containment(
            &forwarded,
            policy.file_credentials(),
            policy.mcp_tools(),
            codex_chatgpt_session,
            job_lifetime,
            policy.proxy_ports(),
            proxy_host,
        )
        .await?
        {
            Some(containment) => {
                // A contained credential the job cannot reach is worse than a loud failure: the run
                // would burn its whole timeout on auth errors. The pinhole comes from `proxy_ports`,
                // so without a range there is no hole for the proxy to be reached through.
                if holder.is_some() && policy.proxy_ports().is_none() {
                    return Err(ExecError::Config(
                        "[sandbox] docker: a contained credential needs [sandbox] proxy_port_range \
                         when egress containment is active — without it the firewall opens no pinhole \
                         and the job cannot reach its model"
                            .into(),
                    ));
                }
                env.extend(containment.env);
                // A file-sourced credential is reached through the client's own flag, not a base-URL
                // variable, so the redirect has to land in the argv the driver spawns.
                effective_command.extend(containment.argv_extra);
                // A vendor MCP tool is reached through the session's MCP server list, so its
                // placeholder lands there — never in the container environment.
                mcp_servers = containment.mcp_servers;
                // File-sourced and vendor credentials join the redactor's exact-value pass too.
                for secret in containment.secrets {
                    if !forwarded_secrets.contains(&secret) {
                        forwarded_secrets.push(secret);
                    }
                }
                _proxy = Some(containment.proxy);
            }
            None => env.extend(forwarded),
        }
    } else {
        env.extend(forwarded);
    }
    Ok(PreparedLaunch {
        codex_session: policy.codex_session_for_command(agent_command),
        env,
        effective_command,
        forwarded_secrets,
        uid,
        gid,
        proxy_host: holder.as_ref().map(|(_, host)| host.clone()),
        holder_name: holder.map(|(name, _)| name),
        mcp_servers,
        resolv_conf: job_resolv_conf,
        _proxy,
        _containment,
    })
}

/// Prepare a RESUMED session turn (docs/specs/session-jobs.md §6.1, §6.4): the netns holder and the
/// job container already exist, so no containment is established and no resolver is written. Only
/// the credential side is re-done: the host Codex session is re-read against THIS turn's lifetime and
/// a fresh credential proxy mints new placeholders behind `proxy_host` (the holder's measured
/// address; the firewall pinhole from `proxy_port_range` still covers it). The env, argv and MCP
/// servers returned are laid over the stale ones the container was created with
/// ([`crate::delivery_orchestrator::SessionInputs::agent_env_overrides`]).
#[cfg(feature = "acp")]
pub(crate) async fn prepare_resume_launch(
    agent_command: &[String],
    policy: &SandboxPolicy,
    identity: &DeliveryAgentIdentity,
    job_lifetime: Duration,
    proxy_host: Option<&str>,
) -> Result<PreparedLaunch, ExecError> {
    let mut env = identity.git_env();
    let codex_chatgpt_session =
        codex_chatgpt_session_for_command(policy, agent_command, job_lifetime)?;
    let mut effective_command = agent_command.to_vec();
    let forwarded = forwarded_agent_env(policy);
    let mut forwarded_secrets: Vec<String> = forwarded.iter().map(|(_, v)| v.clone()).collect();
    let (uid, gid) = job_identity();
    let mut _proxy = None;
    let mut mcp_servers = Vec::new();
    if policy.docker_image().is_some() {
        match start_credential_containment(
            &forwarded,
            policy.file_credentials(),
            policy.mcp_tools(),
            codex_chatgpt_session,
            job_lifetime,
            policy.proxy_ports(),
            proxy_host.unwrap_or(crate::credential_proxy::PROXY_HOST_ALIAS),
        )
        .await?
        {
            Some(containment) => {
                if proxy_host.is_some() && policy.proxy_ports().is_none() {
                    return Err(ExecError::Config(
                        "[sandbox] docker: a contained credential needs [sandbox] proxy_port_range \
                         when egress containment is active"
                            .into(),
                    ));
                }
                env.extend(containment.env);
                effective_command.extend(containment.argv_extra);
                mcp_servers = containment.mcp_servers;
                for secret in containment.secrets {
                    if !forwarded_secrets.contains(&secret) {
                        forwarded_secrets.push(secret);
                    }
                }
                _proxy = Some(containment.proxy);
            }
            None => env.extend(forwarded),
        }
    } else {
        env.extend(forwarded);
    }
    Ok(PreparedLaunch {
        codex_session: policy.codex_session_for_command(agent_command),
        env,
        effective_command,
        forwarded_secrets,
        uid,
        gid,
        holder_name: None,
        mcp_servers,
        resolv_conf: None,
        proxy_host: proxy_host.map(str::to_owned),
        _proxy,
        _containment: None,
    })
}

/// Without the `acp` feature there is no containment path to prepare — fail closed.
#[cfg(not(feature = "acp"))]
pub(crate) async fn prepare_resume_launch(
    _agent_command: &[String],
    _policy: &SandboxPolicy,
    _identity: &DeliveryAgentIdentity,
    _job_lifetime: Duration,
    _proxy_host: Option<&str>,
) -> Result<PreparedLaunch, ExecError> {
    Err(ExecError::AcpRequired)
}

/// `docker start -a -i <container>`: run a PARKED session container again (§6.1). Its command is the
/// orchestrator, fixed at create; it reads the inputs file the host re-wrote into the exchange dir.
pub fn docker_start_argv(container: &str) -> Vec<String> {
    ["docker", "start", "-a", "-i", container]
        .into_iter()
        .map(String::from)
        .collect()
}

/// `docker container inspect --format {{.Image}}`: the image a parked container runs, recorded on
/// the session (§5.4).
pub fn container_image_argv(container: &str) -> Vec<String> {
    [
        "docker",
        "container",
        "inspect",
        "--format",
        "{{.Image}}",
        container,
    ]
    .into_iter()
    .map(String::from)
    .collect()
}

/// Run the **production** preparation and launch construction for one job, hand the resulting argv
/// to `run_payload`, and tear everything down afterwards.
///
/// This is the entrypoint the live containment gate goes through, and it exists because the
/// alternative failed review: a gate that creates its own holder and installs its own plan proves
/// those filters *can* be installed while saying nothing about whether a real job is launched with
/// them. Here the same [`prepare_launch`] a seat calls establishes containment, the same
/// [`SandboxPolicy::launch`] builds the argv, and `netns` is wired from `holder_name` exactly as
/// [`run_agent_job_with_env`] wires it — one code path, exercised rather than re-implemented.
///
/// `run_payload` receives the argv to execute and the holder name, and its return value is passed
/// back. The containment guard lives across the call and is dropped **after** it returns, so a
/// caller that measures cleanup can compare what it saw during the call with what survives after.
///
/// `#[doc(hidden)]`: this is reachable so an integration test can exercise the real path, not an
/// interface for callers. Production code calls `run_agent_job*`.
#[cfg(feature = "acp")]
#[doc(hidden)]
pub async fn with_prepared_launch<R>(
    agent_command: &[String],
    policy: &SandboxPolicy,
    workdir: &Path,
    identity: &DeliveryAgentIdentity,
    job_lifetime: Duration,
    job_deadline_unix: Option<u64>,
    run_payload: impl FnOnce(&AgentLaunch, Option<&str>) -> R,
) -> Result<R, ExecError> {
    let prepared = prepare_launch(
        agent_command,
        policy,
        workdir,
        identity,
        job_lifetime,
        job_deadline_unix,
    )
    .await?;
    let job = JobLaunch {
        workdir,
        env: &prepared.env,
        uid: prepared.uid,
        gid: prepared.gid,
        netns: prepared.holder_name.as_deref(),
        // The resolver the contained job is handed, exactly as `run_agent_job` hands it over
        // (see the production call site). Omitting it here would launch the live containment legs
        // with no `/etc/resolv.conf` mount while production launches with one, so the gates would
        // measure a job that cannot resolve and call it contained.
        resolv_conf: prepared.resolv_conf.as_deref(),
    mcp_servers: &prepared.mcp_servers,
    };
    let launch = policy.launch(&prepared.effective_command, &job)?;
    let outcome = run_payload(&launch, prepared.holder_name.as_deref());
    // `prepared` drops here: proxy first, then the namespace, in the declared field order.
    drop(prepared);
    Ok(outcome)
}

/// Without the `acp` feature there is no containment path to prepare — fail closed.
#[cfg(not(feature = "acp"))]
pub(crate) async fn prepare_launch(
    _agent_command: &[String],
    _policy: &SandboxPolicy,
    _workdir: &Path,
    _identity: &DeliveryAgentIdentity,
    _job_lifetime: Duration,
    _job_deadline_unix: Option<u64>,
) -> Result<PreparedLaunch, ExecError> {
    Err(ExecError::AcpRequired)
}

/// Capture the job container's diagnostics, then remove it, and report both — the tail every docker
/// launch shares ([`run_agent_job_with_env`] and the container-delivery launch in
/// `seller_node::run`). `container` is settled here, so its `Drop` fallback stays quiet. `event_log`
/// is the run's maxplayer event log to copy into the bundle; `secrets` feeds the redactor.
pub(crate) async fn cleanup_job_container(
    mut container: JobContainer,
    workdir: &Path,
    event_log: PathBuf,
    secrets: Vec<String>,
    cleanup: CleanupPolicy,
) {
    let name = container.name().to_owned();
    let destination = job_diagnostics_dir(workdir);
    // Owned: `spawn_blocking` needs `'static`, and this is only ever used in a message.
    let workdir_shown = workdir.display().to_string();
    // Off the runtime, for the reason `AcpDriver::shutdown` gives for its own blocking work: the
    // seller node runs every awarded job as a `spawn_local` task on ONE LocalSet thread, so
    // blocking docker calls here would stall every sibling job for the duration.
    if cleanup == CleanupPolicy::CaptureThenPark {
        let parked = tokio::task::spawn_blocking(move || {
            destination.map(|dir| {
                capture_into(&mut RealDockerCli, &name, &dir, Some(&event_log), &secrets)
            })
        })
        .await;
        container.settle();
        match parked {
            Ok(Some(Err(error))) => eprintln!(
                "sandbox: job_capture=failed container={} error={error}",
                container.name()
            ),
            Ok(_) => eprintln!("sandbox: job_parked=ok container={}", container.name()),
            Err(error) => eprintln!(
                "sandbox: job_parked=unknown container={} error=capture task panicked: {error}",
                container.name()
            ),
        }
        return;
    }
    let reported = tokio::task::spawn_blocking(move || match (cleanup, destination) {
        // Handled above; never removes.
        (CleanupPolicy::CaptureThenPark, _) => CleanupReport {
            capture: CaptureOutcome::SkippedByPolicy(CAPTURE_SKIPPED_PROBE),
            removal: Ok(()),
        },
        (CleanupPolicy::RemoveOnly, _) => {
            remove_only(&mut RealDockerCli, &name, CAPTURE_SKIPPED_PROBE)
        }
        (CleanupPolicy::CaptureThenRemove, Some(dir)) => {
            capture_then_remove(&mut RealDockerCli, &name, &dir, Some(&event_log), &secrets)
        }
        // The workdir is not one `job_workdir` built, so there is nowhere derivable to put the
        // evidence. Still remove the container — a leak would also block the next attempt on this
        // job id — but say plainly that nothing was captured rather than reporting a clean exit.
        // A FAILURE and not a policy skip: this job was owed diagnostics and did not get them.
        (CleanupPolicy::CaptureThenRemove, None) => CleanupReport {
            capture: CaptureOutcome::Failed(format!(
                "no diagnostics directory derivable from the workdir {workdir_shown}"
            )),
            removal: RealDockerCli.run(&force_remove_argv(&name)).map(|_| ()),
        },
    })
    .await;
    // The explicit path ran, so `Drop` must not also fire its fallback and report a
    // `capture_skipped` that did not happen. `settle` records that it RAN, not that it SUCCEEDED —
    // the two legs below carry the outcome.
    container.settle();
    match reported {
        // Reported as two independent facts. A single verdict would collapse "evidence saved, the
        // container is still there" and "container gone, evidence lost" — opposite problems.
        Ok(report) => {
            match &report.capture {
                CaptureOutcome::Written(dir) => eprintln!(
                    "sandbox: job_capture=ok container={} dir={}",
                    container.name(),
                    dir.display()
                ),
                // Emitted rather than stayed silent about: a run with no diagnostics and no line
                // explaining why is the ambiguity `CAPTURE_SKIPPED_MARKER` exists to remove, and
                // a deliberate skip needs the same treatment as a fallback's.
                CaptureOutcome::SkippedByPolicy(reason) => eprintln!(
                    "sandbox: {reason} container={}",
                    container.name()
                ),
                CaptureOutcome::Failed(error) => eprintln!(
                    "sandbox: job_capture=failed container={} error={error}",
                    container.name()
                ),
            }
            match &report.removal {
                Ok(()) => {
                    eprintln!("sandbox: job_cleanup=ok container={}", container.name())
                }
                Err(error) => eprintln!(
                    "sandbox: job_cleanup=failed container={} error={error}",
                    container.name()
                ),
            }
            if report.evidence_lost() {
                eprintln!(
                    "sandbox: job_capture=evidence_lost container={} — the container was removed \
                     and its diagnostics were not saved",
                    container.name()
                );
            }
        }
        // The blocking task itself died, so neither leg has an answer and the container's state is
        // unknown. Saying so is the point: an unreported orphan is the failure mode this work
        // exists to remove.
        Err(error) => eprintln!(
            "sandbox: job_cleanup=unknown container={} error=cleanup task panicked: {error}",
            container.name()
        ),
    }
}

/// One contained credential variable: the env name that carries the secret, the base-URL variable
/// overridden to route it through the proxy, the vendor's default upstream when the operator set no
/// base URL, and the placeholder shape to mint (vendor prefix + random-tail length).
struct ContainedCred {
    /// The credential env var whose value is replaced by a per-job placeholder.
    env: &'static str,
    /// The base-URL env var pointed at the proxy so the client's request reaches it.
    base_url_env: &'static str,
    /// The vendor default upstream, used when the operator set no `base_url_env`.
    default_upstream: &'static str,
    /// The placeholder's vendor prefix (so a client that shape-validates locally does not refuse).
    placeholder_prefix: &'static str,
    /// Random characters after the prefix, chosen to match the vendor credential's length.
    placeholder_random_len: usize,
}

/// The credential variables the #647 proxy CONTAINS: each is removed from the container (replaced by a
/// per-job placeholder) and substituted for the real value at egress. All four use the identical
/// value-based mechanism; they differ only in placeholder shape and which vendor upstream they route
/// to. Verbatim-travel is PROVEN for `ANTHROPIC_API_KEY` (spike: single `x-api-key` header); the other
/// three are contained on the same mechanism but their verbatim-travel is verified by the red-team /
/// throwaway-login test. Fail-closed: if a token is derived rather than sent verbatim, substitution
/// misses and the job cannot authenticate — a break, never a leak.
const CONTAINED_CREDENTIALS: &[ContainedCred] = &[
    ContainedCred {
        env: "ANTHROPIC_API_KEY",
        base_url_env: "ANTHROPIC_BASE_URL",
        default_upstream: "https://api.anthropic.com",
        placeholder_prefix: "sk-ant-api03-",
        placeholder_random_len: 93,
    },
    ContainedCred {
        env: "ANTHROPIC_AUTH_TOKEN",
        base_url_env: "ANTHROPIC_BASE_URL",
        default_upstream: "https://api.anthropic.com",
        placeholder_prefix: "sk-ant-",
        placeholder_random_len: 96,
    },
    ContainedCred {
        env: "CLAUDE_CODE_OAUTH_TOKEN",
        base_url_env: "ANTHROPIC_BASE_URL",
        default_upstream: "https://api.anthropic.com",
        placeholder_prefix: "sk-ant-oat01-",
        placeholder_random_len: 93,
    },
    ContainedCred {
        env: "OPENAI_API_KEY",
        base_url_env: "OPENAI_BASE_URL",
        default_upstream: "https://api.openai.com",
        placeholder_prefix: "sk-",
        placeholder_random_len: 48,
    },
];

/// Whether `name` is a credential variable the proxy contains, across BOTH registries: the built-in
/// [`CONTAINED_CREDENTIALS`] table and the operator's `[sandbox] file_credentials`.
///
/// Both, because containment is the property being audited and it has two sources. A predicate over
/// only the table would report a file-sourced credential as uncontained, and — the direction that
/// actually costs something — would let the doctor's completeness claim be emitted by a check that
/// cannot see half of what it claims about.
fn is_contained_credential(name: &str, file_creds: &[crate::home::FileCredential]) -> bool {
    CONTAINED_CREDENTIALS.iter().any(|cred| cred.env == name)
        || file_creds.iter().any(|cred| cred.env.trim() == name)
}

/// Forwarded variables that would cross into a docker container UNCONTAINED: the operator-added
/// `[sandbox] forward_env` names (beyond the built-in allowlist) that are SET and are NOT one of the
/// contained credential variables — in EITHER registry (the built-in table or `[sandbox]
/// file_credentials`). What remains is operator-added names the daemon cannot recognize: a
/// `MY_AGENT_TOKEN` may well be a credential, and the daemon has no way to know, so it is flagged
/// rather than silently forwarded raw.
///
/// The scope of that claim is exactly "the two registries", never "every credential that exists".
///
/// Empty for a non-docker policy (a host executor inherits the daemon environment; there is no
/// container to leak into). `lookup` injects the environment so the gap is testable. Drives the loud
/// boot log and the doctor WARN (#647 P2).
pub fn uncontained_forwarded_credentials(
    policy: &SandboxPolicy,
    lookup: impl Fn(&str) -> Option<String>,
) -> Vec<String> {
    // `None` ⇒ non-docker (nothing forwarded); `Some(extras)` ⇒ docker, with the operator's extra
    // forward_env names (the built-in allowlist is contained or is a base URL, never raw here).
    let Some(extras) = policy.forward_env() else {
        return Vec::new();
    };
    let mut seen: Vec<&str> = Vec::new();
    let mut out = Vec::new();
    for name in extras {
        let name = name.trim();
        if name.is_empty()
            || is_contained_credential(name, policy.file_credentials())
            || seen.contains(&name)
        {
            continue;
        }
        seen.push(name);
        if lookup(name).is_some_and(|value| !value.trim().is_empty()) {
            out.push(name.to_owned());
        }
    }
    out
}

/// A per-job credential to substitute at egress, and the container-facing rewrite it implies.
#[cfg(feature = "acp")]
struct MintedCredential {
    real: String,
    placeholder: String,
    /// Approved upstream base URLs, primary first — the shape
    /// [`crate::credential_proxy::JobCredential::upstreams`] takes.
    upstreams: Vec<String>,
}

/// One host ChatGPT session and its two container-facing placeholders.
#[cfg(feature = "acp")]
struct MintedCodexSession {
    access_token: String,
    access_placeholder: String,
    account_id: String,
    account_placeholder: String,
}

/// What containment hands back to the launch: the container-facing environment, any argv the client
/// needs in order to reach the proxy, and the running proxy itself (dropped at job end, which revokes
/// every placeholder).
///
/// `argv_extra` exists because redirection is not uniformly an environment variable. A file-sourced
/// credential names the client's own flag instead — measured necessary for `cursor-agent`, whose env
/// base-URL overrides are ignored for credential-bearing traffic.
#[cfg(feature = "acp")]
struct Containment {
    env: Vec<(String, String)>,
    argv_extra: Vec<String>,
    /// One MCP server per `[sandbox] mcp_tools` entry, carrying the placeholder and the proxy's
    /// address — the third redirect shape, beside the env pair and the argv flag: a vendor MCP
    /// tool is reached through the agent's MCP server list, so that is where its redirect lands.
    mcp_servers: Vec<crate::driver::McpServer>,
    /// Every REAL credential value this containment holds — env-sourced, file-sourced, vendor MCP,
    /// Codex — for the capture redactor's exact-value pass ([`PreparedLaunch::forwarded_secrets`]).
    /// The primary control is that none of them enters the container; this is the belt for a
    /// capture that somehow shows one anyway. ⛔ Never printed or formatted into an error.
    secrets: Vec<String>,
    proxy: crate::credential_proxy::RunningProxy,
}

/// The `type` claim minted into a file-credential placeholder.
///
/// A plausible value, NOT a measured requirement: nothing was observed reading it, and the signature
/// cannot be checked by the bearer in any case. Recorded as a choice so a later reader does not treat
/// it as a constraint discovered from the vendor.
#[cfg(feature = "acp")]
const FILE_CREDENTIAL_CLAIM_TYPE: &str = "session";

/// How long a file-credential placeholder claims to be valid.
///
/// Only has to outlast one job — the placeholder is revoked when the proxy drops at job end — but it
/// is generous because the failure is silent and one-sided: a client that refuses an
/// already-expired-looking token never reaches the wire, and the job dies with an auth error that
/// says nothing about `exp`. Rolling per job, never a fixed timestamp.
#[cfg(feature = "acp")]
const FILE_CREDENTIAL_PLACEHOLDER_LIFETIME: std::time::Duration =
    std::time::Duration::from_secs(30 * 24 * 60 * 60);

/// Read one file-sourced credential's real value from the host (#852).
///
/// Called per job rather than cached at daemon start, and that is load-bearing: the operator's
/// standing remediation for an expired session is to log in again, which REWRITES this file. A value
/// cached at startup would survive that re-login and every job would fail to authenticate AFTER being
/// awarded — the most expensive moment to discover a stale credential.
///
/// No error message can carry the file's content: a parse failure reports line and column only, and a
/// missing field names the field, never a value.
#[cfg(feature = "acp")]
fn read_file_credential(cred: &crate::home::FileCredential) -> Result<String, ExecError> {
    read_credential_field(&cred.path, &cred.field, "file_credentials")
}

/// Read one credential from a host JSON file: the top-level string `field` of the object at
/// `path`. Shared by `[sandbox] file_credentials` and `[sandbox] mcp_tools`, so both have the same
/// error shape and the same rule: no error message can carry the file's content — a parse failure
/// reports line and column only, and a missing field names the field, never a value. `table` names
/// the config table for the message.
fn read_credential_field(path: &Path, field: &str, table: &str) -> Result<String, ExecError> {
    let raw = std::fs::read_to_string(path).map_err(|error| {
        ExecError::Config(format!(
            "[sandbox] {table}: cannot read {}: {error}",
            path.display()
        ))
    })?;
    let parsed: serde_json::Value = serde_json::from_str(&raw).map_err(|error| {
        ExecError::Config(format!(
            "[sandbox] {table}: {} is not valid JSON (line {}, column {})",
            path.display(),
            error.line(),
            error.column()
        ))
    })?;
    parsed
        .get(field)
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| {
            ExecError::Config(format!(
                "[sandbox] {table}: {} has no non-empty string field `{field}`",
                path.display()
            ))
        })
}

/// Where the sandbox image installs the Proxy swap transport shim
/// (`docker/maxplayer-sandbox/Dockerfile`). Absolute, like
/// [`crate::delivery_orchestrator::CONTAINER_ORCHESTRATOR_BIN`]: the agent's MCP client spawns it
/// with whatever `PATH` that harness gives a child, and that is not a thing to depend on.
pub const CONTAINER_MCP_BRIDGE_BIN: &str = "/usr/local/bin/mcp-http-bridge";

/// The placeholder shape for a proxied vendor MCP credential: a prefix that says what the value is
/// to a human reading a capture, and a random tail. Nothing shape-validates it — the bridge forwards
/// it and the vendor never sees it — so the prefix is for people, not parsers.
const MCP_TOOL_PLACEHOLDER_PREFIX: &str = "mxp-mcp-";
const MCP_TOOL_PLACEHOLDER_RANDOM_LEN: usize = 48;

/// Split a vendor MCP URL into `(scheme://authority, path_and_query)`.
///
/// The first half is the ONE upstream the credential may be substituted for — what
/// [`crate::credential_proxy::JobCredential::upstreams`] takes and what joins the proxy's
/// destination allowlist. The second half is what the job's client posts to, through the proxy,
/// which forwards it verbatim (`relay` appends the path to the upstream). A URL with no path gets
/// `/`. Userinfo (`user@host`) and a fragment are refused: neither has a meaning here, and a `@`
/// in the authority is how a URL smuggles a different host past a reader.
pub fn split_mcp_url(url: &str) -> Result<(String, String), String> {
    let url = url.trim();
    let Some((scheme, rest)) = url.split_once("://") else {
        return Err("must start with http:// or https://".to_owned());
    };
    if !(scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")) {
        return Err(format!("has scheme {scheme:?}; only http and https are routable"));
    }
    let (authority, path) = match rest.find('/') {
        Some(slash) => (&rest[..slash], &rest[slash..]),
        None => (rest, "/"),
    };
    if authority.is_empty() {
        return Err("has no host".to_owned());
    }
    if authority.contains('@') {
        return Err("must not carry userinfo in the authority".to_owned());
    }
    if path.contains('#') || authority.contains('#') || authority.contains('?') {
        return Err("must not carry a fragment or a query in the host".to_owned());
    }
    let upstream = format!("{}://{authority}", scheme.to_ascii_lowercase());
    if crate::credential_proxy::authority_of(&upstream).is_none() {
        return Err("is not a valid URL".to_owned());
    }
    Ok((upstream, path.to_owned()))
}

/// The MCP server entry a job's session gets for one proxied vendor tool. A pure transform, so a
/// test can assert the real credential is absent and the redirect present without a container, a
/// proxy or a real key — the same reason [`contain_env_values`] is pure.
///
/// `base_url` is the proxy's primary listener as the container reaches it; `path` is the vendor
/// endpoint's path from [`split_mcp_url`]; `placeholder` is this job's stand-in for the credential.
/// The real value is not a parameter, so no code path here can put it on the wire.
///
/// Two shapes, by [`crate::home::McpToolTransport`]:
/// * `Stdio` — the agent spawns [`CONTAINER_MCP_BRIDGE_BIN`] with the three facts as flags. Flags
///   rather than env, because a stdio server's `env` reaches the child only if the harness maps it
///   and `args` reach it whenever a stdio server works at all; the placeholder is not a secret to
///   the job that holds it, so its argv visibility costs nothing.
/// * `Http` — the agent's own MCP client dials the proxy at `base_url + path` with the placeholder
///   as its bearer.
pub fn mcp_tool_server(
    tool: &crate::home::McpToolConfig,
    placeholder: &str,
    path: &str,
    base_url: &str,
) -> crate::driver::McpServer {
    use crate::driver::{EnvVariable, HttpTransport, McpServer, McpServerHttp, McpServerStdio};
    match tool.transport {
        crate::home::McpToolTransport::Stdio => McpServer::Stdio(McpServerStdio {
            name: tool.name.trim().to_owned(),
            command: CONTAINER_MCP_BRIDGE_BIN.to_owned(),
            args: vec![
                "--proxy-url".to_owned(),
                base_url.to_owned(),
                "--path".to_owned(),
                path.to_owned(),
                "--placeholder".to_owned(),
                placeholder.to_owned(),
            ],
            env: Vec::new(),
        }),
        crate::home::McpToolTransport::Http => McpServer::Http(McpServerHttp {
            transport: HttpTransport::Http,
            name: tool.name.trim().to_owned(),
            url: format!("{}{path}", base_url.trim_end_matches('/')),
            headers: vec![EnvVariable {
                name: "Authorization".to_owned(),
                value: format!("Bearer {placeholder}"),
            }],
        }),
    }
}

/// What the seller boot line says about each `[sandbox] mcp_tools` entry: the name, where it
/// routes, the transport, and whether the credential file reads NOW. The read is a probe — the
/// value is discarded here and read again per job — so an unreadable file is a boot-time line the
/// operator sees, not a failure on the first awarded job. The line never carries the value.
pub fn mcp_tool_boot_lines(policy: &SandboxPolicy) -> Vec<String> {
    policy
        .mcp_tools()
        .iter()
        .map(|tool| {
            let route = match split_mcp_url(&tool.url) {
                Ok((upstream, path)) => format!("{upstream}{path}"),
                Err(why) => format!("{} (INVALID: {why})", tool.url),
            };
            let transport = match tool.transport {
                crate::home::McpToolTransport::Stdio => "stdio bridge",
                crate::home::McpToolTransport::Http => "http",
            };
            let credential = match read_credential_field(
                &tool.credential.path,
                &tool.credential.field,
                "mcp_tools",
            ) {
                Ok(_) => format!("credential file {} reads", tool.credential.path.display()),
                Err(error) => format!("credential UNREADABLE — jobs will fail to reach it: {error}"),
            };
            format!(
                "seller node: [sandbox] mcp_tools: {} -> {route} through the credential proxy \
                 ({transport}); {credential}",
                tool.name.trim()
            )
        })
        .collect()
}

/// A per-job vendor MCP credential to substitute at egress (the Proxy swap route).
#[cfg(feature = "acp")]
struct MintedMcpTool {
    real: String,
    placeholder: String,
    /// `scheme://authority` of the vendor endpoint — the one approved upstream.
    upstream: String,
    /// The vendor endpoint's path, which the job's client posts to through the proxy.
    path: String,
}

/// Establish credential containment for a docker job, or `Ok(None)` when no contained credential is
/// present (nothing to contain). For every contained credential the operator forwards, mint a per-job
/// placeholder, register `(placeholder → real, upstream)` with the proxy, and route the vendor's
/// base URL through the proxy.
///
/// File-sourced credentials (`[sandbox] file_credentials`) are handled alongside, differing in three
/// ways: the real value comes from a file rather than an env pair, the placeholder is a parseable JWT
/// rather than prefix-plus-random, and the client is redirected by an argv flag rather than a base-URL
/// variable.
///
/// `Err` on any failure to stand up the proxy or register a credential: the caller turns that into a
/// failed job. This is the no-fallback invariant — the one failure mode that must never silently leave
/// a real credential in the container.
#[cfg(feature = "acp")]
async fn start_credential_containment(
    forwarded: &[(String, String)],
    file_creds: &[crate::home::FileCredential],
    mcp_tools: &[crate::home::McpToolConfig],
    codex_session: Option<crate::codex_subscription::ChatgptSession>,
    job_lifetime: Duration,
    proxy_ports: Option<crate::sandbox_net::PortRange>,
    proxy_host: &str,
) -> Result<Option<Containment>, ExecError> {
    use crate::credential_proxy as proxy;
    use std::sync::Arc;

    // The fixed subscription provider must be the only Codex auth source inside the container.
    // Remove ambient API keys, endpoints, and provider controls before generic containment sees them.
    let forwarded: Vec<(String, String)> = forwarded
        .iter()
        .filter(|(name, _)| {
            codex_session.is_none() || !CODEX_CHATGPT_REMOVED_ENV.contains(&name.trim())
        })
        .cloned()
        .collect();

    let lookup = |key: &str| {
        forwarded
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.clone())
            .filter(|value| !value.trim().is_empty())
    };

    // Resolve which contained credentials are actually present, and the upstream each routes to (the
    // operator's base URL for that vendor, else the vendor default). Collected before the proxy starts
    // so a bad base URL fails the job without leaving a half-started listener.
    let mut minted: Vec<(&'static ContainedCred, MintedCredential)> = Vec::new();
    let mut upstream_hosts: Vec<String> = Vec::new();
    for cred in CONTAINED_CREDENTIALS {
        let Some(real) = lookup(cred.env) else { continue };
        let upstream = lookup(cred.base_url_env)
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| cred.default_upstream.to_owned());
        let host = proxy::authority_of(&upstream).ok_or_else(|| {
            ExecError::Config(format!(
                "[sandbox] docker: {}={upstream} is not a valid URL",
                cred.base_url_env
            ))
        })?;
        if !upstream_hosts.contains(&host) {
            upstream_hosts.push(host);
        }
        minted.push((
            cred,
            MintedCredential {
                real,
                placeholder: proxy::mint_placeholder(cred.placeholder_prefix, cred.placeholder_random_len),
                upstreams: vec![upstream],
            },
        ));
    }
    // File-sourced credentials (#852). Read and validated BEFORE the proxy starts, same rule as the
    // env-sourced ones above: an unreadable file or a missing field fails the job without leaving a
    // half-started listener behind.
    //
    // The placeholder is a JWT, not prefix-plus-random: the client PARSES this value (a malformed one
    // is refused locally and never reaches the wire, which presents as "containment broke the seat"
    // rather than as a bad placeholder). `exp` is per-job and rolling for the same reason a fixed one
    // would be wrong — it would start being refused at a date nothing in the config explains.
    let mut minted_files: Vec<(&crate::home::FileCredential, MintedCredential)> = Vec::new();
    // Every leg authority across every file credential, deduped — each becomes one extra proxy
    // listener, and which listener a request arrives on is what routes it (see
    // [`proxy::start_with_legs`]).
    let mut leg_authorities: Vec<String> = Vec::new();
    for cred in file_creds {
        let real = read_file_credential(cred)?;
        let mut upstreams = Vec::with_capacity(1 + cred.legs.len());
        let primary = cred.upstream.trim().to_owned();
        let host = proxy::authority_of(&primary).ok_or_else(|| {
            ExecError::Config(format!(
                "[sandbox] file_credentials: upstream {primary} is not a valid URL"
            ))
        })?;
        if !upstream_hosts.contains(&host) {
            upstream_hosts.push(host);
        }
        upstreams.push(primary);
        for leg in &cred.legs {
            let upstream = leg.upstream.trim().to_owned();
            let host = proxy::authority_of(&upstream).ok_or_else(|| {
                ExecError::Config(format!(
                    "[sandbox] file_credentials: legs upstream {upstream} is not a valid URL"
                ))
            })?;
            if !upstream_hosts.contains(&host) {
                upstream_hosts.push(host.clone());
            }
            if !leg_authorities.contains(&host) {
                leg_authorities.push(host);
            }
            upstreams.push(upstream);
        }
        minted_files.push((
            cred,
            MintedCredential {
                real,
                placeholder: proxy::mint_jwt_placeholder(
                    FILE_CREDENTIAL_CLAIM_TYPE,
                    FILE_CREDENTIAL_PLACEHOLDER_LIFETIME,
                ),
                upstreams,
            },
        ));
    }

    let minted_codex = codex_session.map(|session| MintedCodexSession {
        access_token: session.access_token().to_owned(),
        access_placeholder: proxy::mint_jwt_placeholder(
            "access",
            job_lifetime
                .checked_add(crate::codex_subscription::ACCESS_TOKEN_MARGIN)
                .unwrap_or(Duration::MAX),
        ),
        account_id: session.account_id().to_owned(),
        account_placeholder: proxy::mint_placeholder("account-", 32),
    });
    if minted_codex.is_some() {
        let host = proxy::authority_of(crate::codex_subscription::CHATGPT_CODEX_UPSTREAM)
            .expect("the fixed ChatGPT Codex upstream is a valid URL");
        if !upstream_hosts.contains(&host) {
            upstream_hosts.push(host);
        }
    }

    // Vendor MCP tools (the Proxy swap route). Read and validated BEFORE the proxy starts, under the
    // same rule as the two kinds above. The placeholder is prefix-plus-random: the bridge forwards
    // it and the vendor never sees it, so nothing shape-validates it.
    let mut minted_mcp: Vec<(&crate::home::McpToolConfig, MintedMcpTool)> = Vec::new();
    for tool in mcp_tools {
        let real =
            read_credential_field(&tool.credential.path, &tool.credential.field, "mcp_tools")?;
        let (upstream, path) = split_mcp_url(&tool.url).map_err(|why| {
            ExecError::Config(format!("[sandbox] mcp_tools: url {} {why}", tool.url))
        })?;
        let host = proxy::authority_of(&upstream).ok_or_else(|| {
            ExecError::Config(format!(
                "[sandbox] mcp_tools: upstream {upstream} is not a valid URL"
            ))
        })?;
        if !upstream_hosts.contains(&host) {
            upstream_hosts.push(host);
        }
        minted_mcp.push((
            tool,
            MintedMcpTool {
                real,
                placeholder: proxy::mint_placeholder(
                    MCP_TOOL_PLACEHOLDER_PREFIX,
                    MCP_TOOL_PLACEHOLDER_RANDOM_LEN,
                ),
                upstream,
                path,
            },
        ));
    }

    if minted.is_empty()
        && minted_files.is_empty()
        && minted_mcp.is_empty()
        && minted_codex.is_none()
    {
        return Ok(None);
    }

    let engine = Arc::new(proxy::ProxyEngine::new(upstream_hosts));
    let running = proxy::start_with_legs(Arc::clone(&engine), proxy_ports, &leg_authorities)
        .await
        .map_err(|error| ExecError::Agent(format!("credential proxy failed to start: {error}")))?;

    // `proxy_host` is the docker alias for an uncontained job and a measured literal address for a
    // namespace-contained one, which cannot resolve the alias at all. Passed in rather than decided
    // here so exactly one value reaches both this URL and the firewall's pinhole.
    let base_url = running.container_base_url_via(proxy_host);
    let mut substitutions: Vec<(String, String)> =
        Vec::with_capacity(minted.len() + minted_files.len() + 2);
    let mut base_url_overrides: Vec<&'static str> = Vec::new();
    for (cred, m) in &minted {
        engine
            .register(proxy::JobCredential {
                placeholder: m.placeholder.clone(),
                real: m.real.clone(),
                substitute_in: proxy::HeaderScope::Any,
                upstreams: m.upstreams.clone(),
            })
            .map_err(|refusal| {
                ExecError::Agent(format!("credential proxy registration refused: {refusal}"))
            })?;
        substitutions.push((m.real.clone(), m.placeholder.clone()));
        if !base_url_overrides.contains(&cred.base_url_env) {
            base_url_overrides.push(cred.base_url_env);
        }
    }

    // File-sourced credentials: register the swap, hand the container the PLACEHOLDER in the variable
    // the operator named, and append the client's own redirect flag to the argv.
    //
    // The real values join `substitutions` BEFORE the env rewrite below, so a forwarded variable that
    // happens to carry the same secret is scrubbed too — the same value-based defence the env-sourced
    // entries get, not a weaker path for arriving from a file.
    let mut placed: Vec<(&crate::home::FileCredential, String)> = Vec::new();
    for (cred, m) in &minted_files {
        engine
            .register(proxy::JobCredential {
                placeholder: m.placeholder.clone(),
                real: m.real.clone(),
                substitute_in: proxy::HeaderScope::Any,
                upstreams: m.upstreams.clone(),
            })
            .map_err(|refusal| {
                ExecError::Agent(format!("credential proxy registration refused: {refusal}"))
            })?;
        substitutions.push((m.real.clone(), m.placeholder.clone()));
        placed.push((cred, m.placeholder.clone()));
    }
    let (file_env, argv_extra) = file_credential_launch_additions(&placed, &base_url, |upstream| {
        proxy::authority_of(upstream)
            .and_then(|authority| running.leg_base_url_via(proxy_host, &authority))
    })?;

    // Vendor MCP tools: register the swap, then hand the session an MCP server entry that carries
    // the PLACEHOLDER and the proxy's address. The primary listener routes it: a request carrying
    // this placeholder forwards to this credential's one upstream, the vendor, and nowhere else.
    //
    // The swap is scoped to the `authorization` header. The bridge sends the placeholder as a
    // bearer, and nowhere else. A job that puts the placeholder in another header gets that header
    // forwarded as written: a vendor that reflects request headers into its body then reflects the
    // placeholder, not the credential.
    //
    // The real values join `substitutions` for the same reason the file credentials' do: a forwarded
    // variable that happens to carry the same secret is scrubbed too.
    let mut mcp_servers = Vec::with_capacity(minted_mcp.len());
    for (tool, m) in &minted_mcp {
        engine
            .register(proxy::JobCredential {
                placeholder: m.placeholder.clone(),
                real: m.real.clone(),
                substitute_in: proxy::HeaderScope::authorization(),
                upstreams: vec![m.upstream.clone()],
            })
            .map_err(|refusal| {
                ExecError::Agent(format!("credential proxy registration refused: {refusal}"))
            })?;
        substitutions.push((m.real.clone(), m.placeholder.clone()));
        mcp_servers.push(mcp_tool_server(tool, &m.placeholder, &m.path, &base_url));
    }

    let mut codex_env = Vec::new();
    if let Some(m) = minted_codex {
        engine
            .register_codex_session(proxy::CodexSessionCredential {
                access_placeholder: m.access_placeholder.clone(),
                access_token: m.access_token.clone(),
                account_placeholder: m.account_placeholder.clone(),
                account_id: m.account_id.clone(),
                upstream: crate::codex_subscription::CHATGPT_CODEX_UPSTREAM.to_owned(),
            })
            .map_err(|refusal| {
                ExecError::Agent(format!(
                    "Codex session proxy registration refused: {refusal}"
                ))
            })?;
        substitutions.push((m.access_token, m.access_placeholder.clone()));
        substitutions.push((m.account_id, m.account_placeholder.clone()));
        codex_env.push((
            "DEFAULT_AUTH_REQUEST".to_owned(),
            crate::codex_subscription::gateway_auth_request_json(
                &base_url,
                &m.access_placeholder,
                &m.account_placeholder,
            ),
        ));
    }

    let mut contained =
        contain_env_values(&forwarded, &substitutions, &base_url_overrides, &base_url);
    // Appended AFTER the rewrite: these pairs carry placeholders, which have nothing to scrub.
    contained.extend(file_env);
    contained.extend(codex_env);
    // The real values, deduplicated: the same secret can arrive from the environment and a file.
    let mut secrets: Vec<String> = Vec::with_capacity(substitutions.len());
    for (real, _) in &substitutions {
        if !real.is_empty() && !secrets.contains(real) {
            secrets.push(real.clone());
        }
    }
    Ok(Some(Containment {
        env: contained,
        argv_extra,
        mcp_servers,
        secrets,
        proxy: running,
    }))
}

/// Rewrite the forwarded env into what the container actually receives: every occurrence of each real
/// credential is replaced by its per-job placeholder (value-based, so an operator-added `[sandbox]
/// forward_env` variable carrying the same secret is scrubbed too — #647 acceptance #2), and each
/// vendor base URL in `base_url_overrides` is pointed at the proxy so the client's request reaches it.
/// No real credential value appears in any returned pair.
///
/// A pure transform so the red-prove test can assert every real credential is absent from the
/// container view without a container, a network, or a real key.
#[cfg(feature = "acp")]
pub fn contain_env_values(
    forwarded: &[(String, String)],
    substitutions: &[(String, String)],
    base_url_overrides: &[&str],
    base_url: &str,
) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = forwarded
        .iter()
        .map(|(key, value)| {
            let mut value = value.clone();
            for (real, placeholder) in substitutions {
                if !real.is_empty() {
                    value = value.replace(real, placeholder);
                }
            }
            (key.clone(), value)
        })
        .collect();
    for name in base_url_overrides {
        match out.iter_mut().find(|(key, _)| key == name) {
            Some(entry) => entry.1 = base_url.to_owned(),
            None => out.push(((*name).to_owned(), base_url.to_owned())),
        }
    }
    out
}

/// What a set of placed file-credential placeholders adds to the launch: the container environment
/// pairs carrying each placeholder, and the argv fragment redirecting the client at the proxy.
///
/// A pure transform, deliberately, so the red-prove can assert the real credential is absent and the
/// redirect present without a container, a network, a proxy or a real key — the same reason
/// [`contain_env_values`] is pure.
///
/// **Every flag in `endpoint_args` gets its own `<flag> <base_url>` pair.** Emitting only the first
/// would contain only the endpoints we happened to name first and leave the rest reaching the vendor
/// with the placeholder — which authenticates nothing and fails the job while the proxy log stays
/// clean, because traffic that never arrives leaves no trace in it.
#[cfg(feature = "acp")]
fn file_credential_launch_additions(
    placed: &[(&crate::home::FileCredential, String)],
    base_url: &str,
    leg_base_url: impl Fn(&str) -> Option<String>,
) -> Result<(Vec<(String, String)>, Vec<String>), ExecError> {
    let mut env = Vec::with_capacity(placed.len());
    let mut argv = Vec::new();
    for (cred, placeholder) in placed {
        env.push((cred.env.clone(), placeholder.clone()));
        for flag in &cred.endpoint_args {
            argv.push(flag.clone());
            argv.push(base_url.to_owned());
        }
        for leg in &cred.legs {
            // The leg listeners were started from this same config, so a missing URL here is a
            // programmer error — refused rather than silently pointing the leg at the primary,
            // which would recreate the exact wrong-host failure legs exist to fix.
            let url = leg_base_url(&leg.upstream).ok_or_else(|| {
                ExecError::Agent(format!(
                    "no leg listener for {} — the proxy was started without it",
                    leg.upstream
                ))
            })?;
            for flag in &leg.endpoint_args {
                argv.push(flag.clone());
                argv.push(url.clone());
            }
        }
    }
    Ok((env, argv))
}

#[cfg(feature = "acp")]
fn classify_run_error(error: crate::engine::EngineError, timeout: AgentRunTimeout) -> ExecError {
    match (error, timeout) {
        (
            crate::engine::EngineError::Driver(crate::driver::DriverError::ResponseTimeout { .. }),
            AgentRunTimeout::JobDeadline { .. },
        ) => ExecError::DeadlineExceeded,
        (
            crate::engine::EngineError::Driver(crate::driver::DriverError::ResponseTimeout {
                request_id,
            }),
            AgentRunTimeout::HarnessProbe(idle),
        ) => ExecError::ProbeIdle { request_id, idle },
        (error, _) => ExecError::Agent(error.to_string()),
    }
}

/// Without the `acp` feature there is no agent runtime — fail closed with the rebuild hint.
#[cfg(not(feature = "acp"))]
pub async fn run_agent_job(
    _agent_command: &[String],
    _policy: &SandboxPolicy,
    _prompt: &str,
    _workdir: &Path,
    _identity: &DeliveryAgentIdentity,
    _timeout: AgentRunTimeout,
) -> Result<AgentRunReport, ExecError> {
    Err(ExecError::AcpRequired)
}

/// Without the `acp` feature there is no agent runtime — fail closed with the rebuild hint.
#[cfg(not(feature = "acp"))]
#[allow(clippy::too_many_arguments)]
pub async fn run_agent_job_with_env(
    _agent_command: &[String],
    _policy: &SandboxPolicy,
    _prompt: &str,
    _workdir: &Path,
    _identity: &DeliveryAgentIdentity,
    _timeout: AgentRunTimeout,
    _agent_env: Option<Vec<(String, String)>>,
) -> Result<AgentRunReport, ExecError> {
    Err(ExecError::AcpRequired)
}

/// Without the `acp` feature there is no agent runtime — fail closed with the rebuild hint.
#[cfg(not(feature = "acp"))]
#[allow(clippy::too_many_arguments)]
pub async fn run_session_agent_in_env(
    _agent_command: &[String],
    _policy: &SandboxPolicy,
    _workdir: &Path,
    _identity: &DeliveryAgentIdentity,
    _timeout: AgentRunTimeout,
    _agent_env: Option<Vec<(String, String)>>,
    _attachments: JobAttachments,
    _resume: Option<String>,
    _wrap_up_at: Option<std::time::SystemTime>,
    _reset_on_empty_reload: bool,
    _release: Box<dyn FnOnce(bool) -> Option<String> + '_>,
    _answer_check: Option<InlineAnswerCheck>,
) -> Result<SessionAgentReport, ExecError> {
    Err(ExecError::AcpRequired)
}

/// Without the `acp` feature there is no agent runtime — fail closed with the rebuild hint.
#[cfg(not(feature = "acp"))]
#[allow(clippy::too_many_arguments)]
pub async fn run_agent_job_in_env(
    _agent_command: &[String],
    _policy: &SandboxPolicy,
    _prompt: &str,
    _workdir: &Path,
    _identity: &DeliveryAgentIdentity,
    _timeout: AgentRunTimeout,
    _agent_env: Option<Vec<(String, String)>>,
    _attachments: JobAttachments,
    _answer_check: Option<InlineAnswerCheck>,
) -> Result<AgentRunReport, ExecError> {
    Err(ExecError::AcpRequired)
}

#[cfg(feature = "acp")]
fn short_hash(input: &str) -> String {
    let digest = Sha256::digest(input.as_bytes());
    hex::encode(&digest[..8])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The uid of an ordinary seller seat's container: the default rows resolve under it.
    const NON_ROOT_UID: u32 = 1000;
    /// A seat whose daemon — and so whose container — runs as root.
    const ROOT_UID: u32 = 0;

    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| s.to_string()).collect()
    }

    fn job<'a>(workdir: &'a Path, env: &'a [(String, String)]) -> JobLaunch<'a> {
        JobLaunch {
            workdir,
            env,
            uid: 1000,
            gid: 1000,
            netns: None,
            mcp_servers: &[],
            resolv_conf: None,
        }
    }

    /// Mirror of the downstream DASHBOARD harness-family classifier: a family substring wins;
    /// present-but-unrecognised (e.g. `npx`) falls through to `other`.
    ///
    /// ⚠ THIS IS NOT THE WIRE VOCABULARY. #784's `crate::agent_presets::HARNESS_FAMILIES` is a
    /// closed enum matched EXACTLY, with no catch-all, and it spells the Claude family
    /// `claude-code`. The two share a name and overlap in most tokens — see
    /// [`the_dashboard_family_vocabulary_is_not_the_wire_family_vocabulary`], which asserts exactly
    /// where they agree and where they diverge so the difference cannot be erased silently.
    ///
    /// ONE mirror, shared by both tests that need it. Two copies of a mirror can drift apart, and a
    /// drifted mirror would quietly stop reflecting the thing it exists to track.
    fn harness_family(id: &str) -> &'static str {
        let s = id.to_ascii_lowercase();
        if s.contains("claude") {
            "claude"
        } else if s.contains("cursor") {
            "cursor"
        } else if s.contains("codex") {
            "codex"
        } else {
            "other"
        }
    }

    #[test]
    fn codex_session_settings_are_command_scoped_and_not_environment() {
        let config = crate::home::parse_config_toml("[sandbox]\nmode='docker'\n[sandbox.harnesses.codex]\nmodel='gpt-5.6-sol'\nreasoning_effort='high'\n").unwrap();
        let policy = SandboxPolicy::from_config(config.sandbox.as_ref()).unwrap();
        assert!(
            policy
                .codex_session_for_command(&["claude-agent-acp".into()])
                .is_none()
        );
        let selected = policy
            .codex_session_for_command(&["/usr/bin/codex-acp".into()])
            .unwrap();
        assert_eq!(
            selected.reasoning_effort,
            crate::home::CodexReasoningEffort::High
        );
        let env = forwarded_agent_env_from(&policy, |_| None);
        assert!(
            env.is_empty(),
            "session options must not create environment overrides"
        );
        let mut config = config.sandbox.unwrap();
        config.mode = crate::home::SandboxMode::Launcher;
        assert!(SandboxPolicy::from_config(Some(&config)).is_err());
    }

    // The default (pass-through) policy launches the agent command exactly as configured: the
    // spawned `(program, args)` reconstruct the configured argv byte-for-byte, at the host workdir,
    // with no wrapper.
    #[test]
    fn passthrough_policy_launches_the_configured_command_byte_identical() {
        let agent_command = argv(&["claude", "--print", "--flag=a b"]);
        let policy = SandboxPolicy::passthrough();
        assert!(policy.is_passthrough());
        assert_eq!(SandboxPolicy::default(), policy);
        let workdir = Path::new("/srv/jobs/j1");
        let launch = policy.launch(&agent_command, &job(workdir, &[])).expect("non-empty command");
        // program = argv0, args = the rest — reconstructing the configured command exactly
        // (byte-identical to before the seam existed), run at the host workdir.
        assert_eq!(launch.program, agent_command[0]);
        assert_eq!(launch.args, agent_command[1..]);
        assert_eq!(
            std::iter::once(launch.program).chain(launch.args).collect::<Vec<_>>(),
            agent_command
        );
        assert_eq!(launch.cwd, workdir);
    }

    // A launcher policy runs the agent command INSIDE the launcher: argv0 becomes the launcher, the
    // configured command follows unchanged.
    #[test]
    fn launcher_policy_makes_the_launcher_argv0() {
        let agent_command = argv(&["claude", "--print"]);
        let launcher = argv(&["bwrap", "--unshare-all", "--"]);
        let policy = SandboxPolicy::wrapped(launcher.clone());
        assert!(!policy.is_passthrough());
        let launch = policy.launch(&agent_command, &job(Path::new("/w"), &[])).expect("command");
        assert_eq!(launch.program, launcher[0]);
        let spawned: Vec<String> = std::iter::once(launch.program).chain(launch.args).collect();
        let expected: Vec<String> = launcher.iter().chain(agent_command.iter()).cloned().collect();
        assert_eq!(spawned, expected);
    }

    // An empty agent command is a misconfig under every policy — a wrapper alone is not runnable.
    #[test]
    fn empty_agent_command_fails_closed() {
        let policy = SandboxPolicy::wrapped(argv(&["bwrap"]));
        let err = policy.launch(&[], &job(Path::new("/w"), &[])).expect_err("refused");
        assert!(matches!(err, ExecError::Config(_)));
    }

    /// Whether `arg` names the seller home DIRECTORY — `.maxplayer` occurring as a whole path
    /// component, under either anchoring: absolute (`/home/seller/.maxplayer/…`) or relative
    /// (`.maxplayer/…` at the start of the value).
    ///
    /// A component match and not a substring match, because the project's docker label namespace
    /// (`ai.maxplayer.job`) contains the same letters while naming no path at all. Terminators are
    /// `/`, `:` (a `-v src:dst` value ends the source there) and end-of-string.
    fn names_home_dir(arg: &str) -> bool {
        const HOME_COMPONENT: &str = ".maxplayer";
        let bytes = arg.as_bytes();
        let mut from = 0usize;
        while let Some(offset) = arg[from..].find(HOME_COMPONENT) {
            let at = from + offset;
            let end = at + HOME_COMPONENT.len();
            let starts_component = at == 0 || bytes[at - 1] == b'/';
            let ends_component =
                end == bytes.len() || bytes[end] == b'/' || bytes[end] == b':';
            if starts_component && ends_component {
                return true;
            }
            from = at + 1;
        }
        false
    }

    // A docker policy mounts ONLY the per-job workdir at the container mount point, so no host path
    // outside the workdir — $MAXPLAYER_HOME included — is reachable in the container by construction.
    #[test]
    fn docker_policy_mounts_only_the_job_workdir() {
        let agent_command = argv(&["claude-agent-acp"]);
        let policy = SandboxPolicy::docker(DockerPolicy {
            image: "maxplayer-sandbox:latest".into(),
            forward_env: Vec::new(),
            runtime: None,
            network: None,
            proxy_ports: None,
            file_credentials: Vec::new(),
            mcp_tools: Vec::new(),
            dns_servers: Vec::new(),
            container_delivery: None,
        });
        let env = vec![("GIT_AUTHOR_NAME".to_string(), "maxplayer-seller-abcd".to_string())];
        let workdir = Path::new("/home/seller/.maxplayer/seller-jobs/job1");
        let launch = policy.launch(&agent_command, &job(workdir, &env)).expect("command");

        assert_eq!(launch.program, "docker");
        // The ACP session runs at the in-container mount point, never the host path.
        assert_eq!(launch.cwd, Path::new(CONTAINER_WORKDIR));
        // Exactly one bind mount, and it is the job workdir → the container mount point.
        let mounts: Vec<&String> = launch
            .args
            .iter()
            .zip(launch.args.iter().skip(1))
            .filter(|(flag, _)| flag.as_str() == "-v")
            .map(|(_, value)| value)
            .collect();
        assert_eq!(mounts, vec![&format!("{}:{CONTAINER_WORKDIR}", workdir.display())]);
        // The seller's home path never appears anywhere in the argv — not as a mount, not elsewhere.
        //
        // The needle tests `.maxplayer` as a PATH COMPONENT rather than as a substring, because a
        // path is the property and a substring is only a token that usually accompanies it. A bare
        // `contains(".maxplayer")` also matches this project's docker LABEL namespace
        // (`ai.maxplayer.…`, carried by both `JOB_LABEL` and `sandbox_netns::HOLDER_LABEL`), which
        // reaches no host filesystem; and anchoring it to `/.maxplayer` instead would trade that
        // false positive for a false NEGATIVE, silently dropping any leak that arrives as a relative
        // path. Component-matching keeps both anchorings and excludes the label by structure.
        let leaks = |args: &[String]| {
            args.iter().any(|a: &String| names_home_dir(a) && !a.contains("seller-jobs/job1"))
        };
        assert!(
            !leaks(&launch.args),
            "no host $MAXPLAYER_HOME path leaks into the container argv: {:?}",
            launch.args
        );
        // Controls in BOTH directions. The assertion above passes by matching nothing, which is also
        // exactly what a broken needle does — so the same predicate is shown firing on real leaks and
        // staying silent on the label that is not one.
        assert!(
            leaks(&[format!("/home/seller/.maxplayer:{CONTAINER_WORKDIR}")]),
            "an absolute host-home mount must be detected"
        );
        assert!(
            leaks(&[format!(".maxplayer/id_ed25519:{CONTAINER_WORKDIR}")]),
            "a RELATIVE host-home path must be detected too — anchoring the needle to a leading \
             slash would have missed this one"
        );
        assert!(
            !leaks(&[format!("{JOB_LABEL}=job1")]),
            "the docker label namespace is not a host path and must not be reported as a leak"
        );
        // Runs as the seller uid/gid and carries the delivery-identity env.
        assert!(windowed(&launch.args, &["--user", "1000:1000"]));
        assert!(windowed(&launch.args, &["-e", "GIT_AUTHOR_NAME=maxplayer-seller-abcd"]));
        // The image precedes the agent command, which is the final argv segment.
        assert_eq!(launch.args.last().map(String::as_str), Some("claude-agent-acp"));
    }

    fn docker_policy_for_probe() -> SandboxPolicy {
        SandboxPolicy::docker(DockerPolicy {
            image: "maxplayer-sandbox:probe".into(),
            forward_env: Vec::new(),
            runtime: None,
            network: None,
            proxy_ports: None,
            file_credentials: Vec::new(),
            mcp_tools: Vec::new(),
            dns_servers: Vec::new(),
            container_delivery: None,
        })
    }

    /// The resolver file reaches the job as a read-only bind mount at `/etc/resolv.conf`, and only
    /// when containment wrote one.
    ///
    /// Both halves matter. Without the mount the job keeps docker's `127.0.0.11`, which under gVisor
    /// never answers; without `:ro` a stranger's job can rewrite the file and point its own lookups
    /// wherever it likes, inside a namespace whose port 53 is open to the addresses we chose.
    #[test]
    fn the_resolver_file_is_mounted_read_only_at_etc_resolv_conf_and_only_when_one_was_written() {
        let policy = docker_policy_for_probe();
        let dir = ProbeDir::new("resolv");
        let workdir = dir.path();
        let (uid, gid) = job_identity();
        let command = argv(&["claude-agent-acp"]);
        let render = |resolv_conf: Option<&Path>| -> Vec<String> {
            let launch = policy
                .launch(
                    &command,
                    &JobLaunch { workdir, env: &[], uid, gid, netns: None, mcp_servers: &[], resolv_conf },
                )
                .expect("a job renders");
            std::iter::once(launch.program).chain(launch.args).collect()
        };

        let path = PathBuf::from("/var/tmp/resolv-job-7.conf");
        let with = render(Some(path.as_path()));
        let mount = with
            .windows(2)
            .find(|pair| pair[0] == "-v" && pair[1].contains("/etc/resolv.conf"))
            .expect("the resolver mount is rendered");
        assert_eq!(
            mount[1], "/var/tmp/resolv-job-7.conf:/etc/resolv.conf:ro",
            "the exact source path, the exact container path, and read-only"
        );

        // Without a written file the flag is absent entirely: a seat that never established
        // containment is left exactly as it was, not handed an empty or missing mount source.
        let without = render(None);
        assert!(
            !without.iter().any(|arg| arg.contains("/etc/resolv.conf")),
            "an uncontained job must not gain a resolver mount: {without:?}"
        );
        assert_eq!(
            with.len(),
            without.len() + 2,
            "the mount is the only difference between the two argvs"
        );
    }

    /// A REAL throwaway directory, because `probe_launch_argv` refuses one that does not exist — and
    /// it refuses it for a measured reason (docker would create the bind source root-owned). A test
    /// passing a convenient `/w/probe` would be asserting against the refusal arm without noticing.
    struct ProbeDir(PathBuf);

    impl ProbeDir {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir()
                .join(format!("maxplayer-probe-{}-{name}", std::process::id()));
            std::fs::create_dir_all(&path).expect("lay out the throwaway probe workdir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for ProbeDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    // The guard on the workdir, both directions. Measured with a live daemon: a non-existent bind
    // source is created by docker as `uid=0 gid=0 mode=755`, and the container — running as the job's
    // uid — then cannot write its own workdir. A `--version` probe writes nothing and still exits 0,
    // so that misconfiguration is INVISIBLE in the result: the probe answers correctly while standing
    // in an environment no job would ever get.
    //
    // Both arms asserted, because a guard that only ever refuses is indistinguishable from a broken
    // renderer.
    #[test]
    fn a_probe_workdir_that_does_not_exist_is_refused_and_a_real_one_renders() {
        let policy = docker_policy_for_probe();
        let probe_command = argv(&["cargo", "--version"]);

        let missing = std::env::temp_dir()
            .join(format!("maxplayer-probe-absent-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&missing);
        let refused = probe_launch_argv(&policy, &probe_command, &missing);
        assert!(
            matches!(refused, Err(ExecError::Config(_))),
            "a missing bind source must be refused, not passed to docker: {refused:?}"
        );

        // The positive control: the same call with a real directory renders.
        let dir = ProbeDir::new("guard");
        assert!(
            probe_launch_argv(&policy, &probe_command, dir.path()).is_ok(),
            "an existing workdir must render — otherwise the refusal above proves nothing"
        );
    }

    // #802, and the reason this seam exists: the two renderers disagree about docker, and only one of
    // them can reach a docker seat.
    //
    // TWO OPPOSING SIDES IN ONE TEST, deliberately. Asserting only that `probe_launch_argv` returns
    // an argv would pass just as well if `wrap` had quietly started returning one too — and then the
    // probe would have a host-argv fallback available again, which is the exact mistake this closes.
    // So the refusal is asserted beside the reach: `wrap` still yields NOTHING under docker, and the
    // probe path yields a real `docker run`.
    #[test]
    fn a_docker_policy_yields_no_host_argv_but_does_yield_a_probe_launch() {
        let policy = docker_policy_for_probe();
        let probe_command = argv(&["cargo", "--version"]);

        // The old seam. `None` is correct here and must stay correct: a caller with no job to launch
        // has no mount, uid or env to build a container from, so there is nothing safe to return.
        assert!(
            policy.wrap(&probe_command).is_none(),
            "wrap must keep refusing docker — a host argv here is the wrong-environment probe"
        );

        // The new seam, total over the executor the primary one actually is.
        let dir = ProbeDir::new("reach");
        let rendered = probe_launch_argv(&policy, &probe_command, dir.path())
            .expect("a docker policy renders a probe launch");
        assert_eq!(rendered.first().map(String::as_str), Some("docker"));
        assert!(windowed(
            &rendered,
            &["-v", &format!("{}:{CONTAINER_WORKDIR}", dir.path().display())]
        ));
        // The probe command is the trailing segment, after the image — so what runs inside the
        // container is the probe, not something the renderer appended.
        assert_eq!(
            rendered[rendered.len() - 2..],
            probe_command[..],
            "the probe command is the final argv segment: {rendered:?}"
        );
        assert!(
            rendered.contains(&"maxplayer-sandbox:probe".to_owned()),
            "the operator's real image, never a stand-in: {rendered:?}"
        );
    }

    // The probe carries a `--user`, and it is the awarded-job path's OWN identity expression rather
    // than a number written down twice.
    //
    // The sandbox image creates no user and sets no `USER`, so a `docker run` WITHOUT `--user` is
    // root — and a root probe can see and execute what a job cannot, advertising a capability the job
    // does not have. That failure passes every test someone would think to run and shows up only when
    // a buyer's sats are on it, so the flag's presence is asserted directly, not inferred.
    #[test]
    fn the_probe_runs_as_the_identity_an_awarded_job_gets() {
        let dir = ProbeDir::new("identity");
        let rendered = probe_launch_argv(
            &docker_policy_for_probe(),
            &argv(&["cargo", "--version"]),
            dir.path(),
        )
        .expect("renders");

        let (uid, gid) = job_identity();
        assert!(
            windowed(&rendered, &["--user", &format!("{uid}:{gid}")]),
            "the probe's --user must be job_identity() — the same call run_agent_job makes: {rendered:?}"
        );
        // Presence, separately from value: `job_identity()` legitimately returns (0, 0) when the
        // daemon runs as root, and then `--user 0:0` is the honest answer. What must never happen is
        // the flag being absent, because THAT is root-by-omission on any uid.
        assert!(
            rendered.iter().any(|part| part == "--user"),
            "a docker probe without --user is root, because the image sets no USER: {rendered:?}"
        );
    }

    // #357's blast radius, discharged structurally rather than promised.
    //
    // A second container-argv builder is how the job path and the probe path drift, and a bad
    // launcher argv does not fail one probe — it fails EVERY job the seat is offered. So the probe
    // constructs nothing: it calls the same `launch` the awarded-job path calls. This asserts that
    // consequence directly — for one policy and one workdir, the probe argv and a job argv are
    // identical up to the trailing command — which is only true if there is exactly one builder.
    //
    // The comparison is against a job with no env, because the probe deliberately carries none: it
    // asks whether a binary resolves, which needs no secret, so no secret is put where a container
    // could read it.
    #[test]
    fn the_probe_argv_and_a_job_argv_differ_only_in_the_trailing_command() {
        let policy = docker_policy_for_probe();
        let dir = ProbeDir::new("parity");
        let workdir = dir.path();
        let (uid, gid) = job_identity();

        let job_command = argv(&["claude-agent-acp"]);
        let job_launch = policy
            .launch(
                &job_command,
                &JobLaunch { workdir, env: &[], uid, gid, netns: None, mcp_servers: &[], resolv_conf: None },
            )
            .expect("a job renders");
        let job_argv: Vec<String> =
            std::iter::once(job_launch.program).chain(job_launch.args).collect();

        let probe_command = argv(&["cargo", "--version"]);
        let probe_argv = probe_launch_argv(&policy, &probe_command, workdir).expect("renders");

        let job_prefix = &job_argv[..job_argv.len() - job_command.len()];
        let probe_prefix = &probe_argv[..probe_argv.len() - probe_command.len()];
        assert_eq!(
            job_prefix, probe_prefix,
            "every flag before the command must match the job path byte-for-byte — a difference here \
             is a second argv builder, and #357 is what that costs"
        );
        // And the only difference really is the command, so the assertion above is not vacuous.
        assert_ne!(job_argv, probe_argv);
    }

    /// A REAL SELLER DEADLINE REACHES A REAL CONTAINER'S LABEL, AND DECIDES A REAL SWEEP.
    ///
    /// #996 R3/3 asked for exactly this, and the module did not have it. The unit test
    /// `sandbox_netns::tests::the_production_deadline_reaches_the_container_and_decides_the_sweep`
    /// builds the stamp BY HAND and feeds it to a hand-written listing, so it would still pass if
    /// this call site stopped carrying the deadline altogether — it tests the arithmetic, not the
    /// wiring. This drives the product's own path end to end: [`prepare_launch`] →
    /// [`crate::sandbox_netns::launch_cleanup_stamp`] → `docker run --label` →
    /// [`crate::sandbox_netns::list_owned_argv`] → [`crate::sandbox_netns::parse_owned_listing`]
    /// → [`crate::sandbox_netns::partition_owned`], and reads the stamp back out of the container
    /// a real daemon actually created.
    ///
    /// **The mutation control that makes it worth running:** the job lifetime (60s) and the job
    /// deadline (+24h) are far apart ON PURPOSE, so dropping the deadline moves the recorded
    /// stamp by nearly a day and reds the stamp assertion. A green that cannot go red is
    /// decoration.
    ///
    /// **Which call site this guards — precisely, because the earlier wording did not.** This
    /// test enters at [`prepare_launch`] with a deadline it constructs ITSELF, so it guards the
    /// `launch_cleanup_stamp` argument at the `prepare_launch` end and nothing upstream of it.
    /// It does NOT guard the forwarding edge inside [`run_agent_job_with_env`], where a real
    /// seller deadline actually crosses into the launch as `timeout.deadline_unix()`: replacing
    /// THAT argument with `None` leaves this test green, because this test supplies the very
    /// value the mutation removes. Calling it "the production call site", singular, is how the
    /// bypassed caller went unnoticed. The sibling below
    /// (`a_seller_deadline_crosses_run_agent_job_with_env_into_the_daemon_label`) covers that
    /// edge; both are kept, because they fail for different reasons.
    ///
    /// `#[ignore]` rather than an env-var early return, for the reason the probe test above states:
    /// a test that returns early when its precondition is missing reports as PASSED.
    #[cfg(feature = "acp")]
    #[tokio::test]
    #[ignore = "live: needs a docker daemon, MAXPLAYER_HOLDER_IMAGE and the netfilter sidecar image"]
    async fn a_seller_deadline_reaches_the_daemon_label_and_decides_the_sweep() {
        use crate::sandbox_netns::{
            cleanup_after_unix, list_owned_argv, parse_owned_listing, partition_owned, ROLE_HOLDER,
        };

        let image = std::env::var("MAXPLAYER_HOLDER_IMAGE").expect(
            "set MAXPLAYER_HOLDER_IMAGE to a job image — this test measures a real container and \
             has nothing to say without one",
        );
        // A seat THIS INVOCATION alone owns, and a scope that releases what it created even when
        // an assertion panics. The shared constant that stood here made `list_owned_argv(&seat)`
        // match every concurrent run on the daemon, so two runs with a same-second deadline could
        // assert on — and then force-remove — each other's containers.
        let scope = LiveScope::new("e2e");
        let seat = scope.seat.clone();
        let identity = DeliveryAgentIdentity::for_seller(&seat);
        let tag = scope.network.clone();

        // The workdir's last component IS the job id the launch derives its container names from.
        let workdir = scope.workdir.clone();
        let job_id = job_id_of(&workdir);

        let policy = SandboxPolicy::docker(DockerPolicy {
            image,
            forward_env: Vec::new(),
            runtime: std::env::var("MAXPLAYER_RUNSC_RUNTIME").ok(),
            network: Some(tag.clone()),
            proxy_ports: None,
            file_credentials: Vec::new(),
            dns_servers: Vec::new(),
            container_delivery: None,
        mcp_tools: Vec::new(),
        });

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("a clock")
            .as_secs();
        let deadline = now + 86_400;
        let lifetime = Duration::from_secs(60);

        let prepared = prepare_launch(
            &["sh".to_owned()],
            &policy,
            &workdir,
            &identity,
            lifetime,
            Some(deadline),
        )
        .await
        .expect("containment must establish");

        // Read the labels back through the PRODUCTION listing argv, never a hand-written docker ps.
        let argv = list_owned_argv(&seat);
        let listed = std::process::Command::new(&argv[0])
            .args(&argv[1..])
            .output()
            .expect("docker ps must run");
        let owned = parse_owned_listing(&String::from_utf8_lossy(&listed.stdout));
        assert!(
            !owned.is_empty(),
            "the launch's containers must be visible to the production listing argv"
        );

        let expected = cleanup_after_unix(deadline);
        let if_dropped = cleanup_after_unix(now + lifetime.as_secs());
        for container in &owned {
            assert_eq!(
                container.cleanup_after,
                Some(expected),
                "the daemon recorded a stamp that is not this job's deadline plus the grace; \
                 {if_dropped} would mean the call site stopped carrying Some(deadline)"
            );
        }

        // Per-role provenance, asserted on labels a real daemon wrote rather than on a fixture.
        let holder = owned
            .iter()
            .find(|container| container.role.as_deref() == Some(ROLE_HOLDER))
            .expect("the launch created a holder");
        assert_eq!(
            holder.holder_job.as_deref(),
            Some(job_id.as_str()),
            "a production holder names its job in the holder column"
        );
        assert_eq!(
            holder.helper_job, None,
            "and never wears the helper label — the shape the sweep must read per role"
        );

        // The decision itself, from those same records: kept inside the deadline, swept past it.
        let inside = partition_owned(&owned, &seat, deadline);
        assert!(
            !inside.removable.contains(&holder.id),
            "a holder inside its job's deadline is never removable: {inside:?}"
        );
        assert!(
            !inside.skipped.iter().any(|(id, _)| id == &holder.id),
            "and it is readable, not refused: {inside:?}"
        );
        let past = partition_owned(&owned, &seat, expected);
        assert!(
            past.removable.contains(&holder.id),
            "past the deadline plus the grace the holder is swept: {past:?}"
        );

        drop(prepared);
        // Containers, network and workdir are released by `scope` on the way out — including on
        // the panic paths above, which this trailing block never reached.
    }

    /// Everything one live launch owns on the daemon, released on the way out.
    ///
    /// The seat is the isolation boundary: `list_owned_argv` selects BY SEAT, so a seat this
    /// invocation alone owns is what stops two concurrent runs from listing, asserting on, and
    /// then force-removing each other's containers. Teardown lives in `Drop` because a trailing
    /// block of `docker rm` calls is skipped entirely when an assertion panics — which is the
    /// path a failing test takes, and therefore the path that most needs to clean up.
    #[cfg(feature = "acp")]
    /// What this invocation actually DID to a named resource.
    ///
    /// A name is not ownership. The guard holds both names from its first instant — that is what
    /// closes the orphan window — but holding a name says nothing about whether this invocation
    /// created the thing it names. Teardown that deletes by name alone will, after a failed
    /// create, happily remove a resource that already belonged to somebody else.
    ///
    /// `Uncertain` is the honest third state: the attempt ran and its outcome could not be
    /// established. It is REPORTED and never deleted, because deleting on a guess is exactly the
    /// failure this distinction exists to prevent.
    #[cfg(feature = "acp")]
    #[derive(Clone, Copy)]
    enum Held {
        /// Named only. Nothing was created, so there is nothing to remove.
        Proposed,
        /// This invocation created it and saw it succeed. Teardown owns it.
        Acquired,
        /// The attempt ran and the result is not established. Report, never delete.
        Uncertain,
    }

    /// The three outcomes a docker invocation really has.
    ///
    /// Collapsing "the command ran and said no" into "docker could not be run" is what lets a
    /// failed observation be read as a fact about the world. Teardown has to tell them apart.
    #[cfg(feature = "acp")]
    enum Ran {
        /// Exited zero; payload is trimmed stdout.
        Ok(String),
        /// Ran and exited nonzero; payload is the diagnostic.
        Failed(String),
        /// Never ran at all; payload is why not.
        Unavailable(String),
    }

    #[cfg(feature = "acp")]
    struct LiveScope {
        seat: String,
        network: String,
        workdir: std::path::PathBuf,
        /// Whether THIS invocation created the docker network named above.
        network_state: Held,
        /// Whether THIS invocation created the workdir named above.
        workdir_state: Held,
        /// The launch thread, owned by the scope rather than by the test body. A panic in an
        /// assertion unwinds past every line after it — including a trailing `join` — so a handle
        /// the body owns is a handle that gets DETACHED at exactly the moment teardown begins.
        /// Owned here, it is finished and joined on both paths before a single container is
        /// removed.
        runner: Option<std::thread::JoinHandle<()>>,
        /// Asks a still-running launch to stop, so the unwind path does not have to wait out the
        /// run's whole remaining window before it can tear down.
        cancel: Option<tokio::sync::oneshot::Sender<()>>,
    }

    #[cfg(feature = "acp")]
    static LIVE_SCOPE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    #[cfg(feature = "acp")]
    impl LiveScope {
        /// Teardown's only reporting primitive.
        ///
        /// `eprintln!` PANICS if the write fails — documented behaviour, including a nonblocking
        /// stderr returning `WouldBlock`. Reached from `Drop`, that panic either skips the cleanup
        /// that follows it or double-panics during an assertion unwind and ABORTS the process,
        /// destroying the very failure the test was reporting. Best-effort by construction.
        fn report(line: &str) {
            use std::io::Write as _;
            let _ = writeln!(std::io::stderr(), "{line}");
        }

        /// Never panics. `Drop` calls this while an assertion may already be unwinding.
        ///
        /// The three-way result is the point: a nonzero exit means docker answered and refused,
        /// while a spawn error means docker never ran. Those license different conclusions about
        /// what exists, so they are not flattened into one boolean.
        fn docker(args: &[&str]) -> Ran {
            match std::process::Command::new("docker")
                .args(args)
                .stdin(std::process::Stdio::null())
                .output()
            {
                Ok(out) if out.status.success() => {
                    Ran::Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
                }
                Ok(out) => {
                    let code = out
                        .status
                        .code()
                        .map(|c| c.to_string())
                        .unwrap_or_else(|| "signal".to_owned());
                    Ran::Failed(format!(
                        "exit {code}: {}",
                        String::from_utf8_lossy(&out.stderr).trim()
                    ))
                }
                Err(err) => Ran::Unavailable(format!("could not run `docker`: {err}")),
            }
        }

        /// 64 hex characters — the shape of a real seat — but unique to this invocation. The pid
        /// alone repeats across hosts and after wrap, so the wall clock and a process-local
        /// counter are mixed in; two tests in one binary must not collide either.
        ///
        /// The RESOURCE NAME carries its own token rather than a prefix of the seat. `&seat[..24]`
        /// looked like it carried that entropy and did not: it is the 16 pid hex digits plus the
        /// first 8 digits of `as_secs()`, and for a ~1.79e9 timestamp those 8 are ALL ZERO. The
        /// name therefore collapsed to the pid, and pid reuse against leftovers reused the name.
        /// The token below keeps the low seconds, the nanoseconds and the sequence — the fields
        /// that actually differ between two invocations.
        fn new(kind: &str) -> Self {
            let since = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("a clock");
            let sequence = LIVE_SCOPE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let seat = format!(
                "{:016x}{:016x}{:016x}{:016x}",
                std::process::id(),
                since.as_secs(),
                since.subsec_nanos(),
                sequence,
            );
            let token = format!(
                "{:08x}{:08x}{:08x}{:04x}",
                std::process::id(),
                (since.as_secs() & 0xffff_ffff) as u32,
                since.subsec_nanos(),
                (sequence & 0xffff) as u16,
            );
            let network = format!("mx996-{kind}-{token}");
            let workdir = std::env::temp_dir().join(&network);

            // OWNERSHIP FIRST, but ownership is STATE, not a name. The guard exists before
            // anything fallible runs, so no resource is ever created with nobody responsible for
            // it; each resource is then marked acquired only when this invocation has SEEN it
            // created. A panic below unwinds through `Drop`, which removes exactly what was
            // acquired and reports the rest.
            let mut scope = Self {
                seat,
                network,
                workdir,
                network_state: Held::Proposed,
                workdir_state: Held::Proposed,
                runner: None,
                cancel: None,
            };

            match Self::docker(&["network", "create", &scope.network]) {
                Ran::Ok(_) => scope.network_state = Held::Acquired,
                Ran::Failed(why) => {
                    // docker answered and refused. An exit code alone cannot rule out a partial
                    // create, so the name is UNCERTAIN: teardown reports it and deletes nothing.
                    scope.network_state = Held::Uncertain;
                    panic!("could not create the test network {}: {why}", scope.network);
                }
                Ran::Unavailable(why) => {
                    // docker never ran, so nothing was created and the name stays PROPOSED.
                    panic!("could not create the test network {}: {why}", scope.network);
                }
            }

            // `create_dir_all` accepts an existing directory, which would let a path this
            // invocation did NOT create be torn down as if it had. `create_dir` fails with
            // `AlreadyExists` instead, so ownership is decided by this call rather than by
            // whatever happens to be on the filesystem.
            match std::fs::create_dir(&scope.workdir) {
                Ok(()) => scope.workdir_state = Held::Acquired,
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                    // Not ours: left PROPOSED so teardown never removes it. The network above IS
                    // ours, and its cleanup still runs on the way out of this panic.
                    panic!(
                        "the workdir {} already exists and was not created by this invocation",
                        scope.workdir.display()
                    );
                }
                Err(err) => {
                    scope.workdir_state = Held::Uncertain;
                    panic!("could not create the workdir {}: {err}", scope.workdir.display());
                }
            }

            scope
        }

        /// Hand the launch thread to the scope. After this the thread is owned on every exit
        /// path, including an unwind out of a failing assertion.
        fn own_runner(
            &mut self,
            runner: std::thread::JoinHandle<()>,
            cancel: tokio::sync::oneshot::Sender<()>,
        ) {
            self.runner = Some(runner);
            self.cancel = Some(cancel);
        }

        /// Cancel-and-join. Idempotent, because `Drop` calls it too: the success path and the
        /// unwind path therefore go through exactly the same ordering.
        fn finish_runner(&mut self) {
            if let Some(cancel) = self.cancel.take() {
                // The receiver is gone if the launch already returned; that is a finished runner,
                // not an error.
                let _ = cancel.send(());
            }
            if let Some(runner) = self.runner.take() {
                if runner.join().is_err() {
                    // Fallible write: reporting the panic must not skip the cleanup that follows.
                    Self::report(&format!(
                        "live scope {}: the launch thread panicked",
                        self.network
                    ));
                }
            }
        }
    }

    #[cfg(feature = "acp")]
    impl Drop for LiveScope {
        fn drop(&mut self) {
            // ORDERING IS THE CONTRACT: the runner is cancelled and JOINED before a single
            // removal, so a launch cannot still be creating containers while teardown removes
            // them. On a failing assertion this is the only place that join happens.
            self.finish_runner();

            let mut failures: Vec<String> = Vec::new();
            // Two passes. The first removes what the run created; the second catches anything
            // that appeared while the first was still running, which a single listing misses.
            for _ in 0..2 {
                let argv = crate::sandbox_netns::list_owned_argv(&self.seat);
                match std::process::Command::new(&argv[0]).args(&argv[1..]).output() {
                    Ok(listed) if listed.status.success() => {
                        let owned = crate::sandbox_netns::parse_owned_listing(
                            &String::from_utf8_lossy(&listed.stdout),
                        );
                        if owned.is_empty() {
                            break;
                        }
                        for container in &owned {
                            match Self::docker(&["rm", "--force", &container.id]) {
                                Ran::Ok(_) => {}
                                Ran::Failed(why) | Ran::Unavailable(why) => {
                                    failures.push(format!("rm {}: {why}", container.id));
                                }
                            }
                        }
                    }
                    Ok(listed) => {
                        // A FAILED OBSERVATION IS NOT AN EMPTY SET. `docker ps` exiting nonzero
                        // with empty stdout parses as "this seat owns nothing"; concluding that
                        // turns a broken instrument into a clean bill of health. Keep the status
                        // and stderr, report them, and stop — without claiming anything is absent.
                        let code = listed
                            .status
                            .code()
                            .map(|c| c.to_string())
                            .unwrap_or_else(|| "signal".to_owned());
                        failures.push(format!(
                            "could not list this seat's containers: exit {code}: {} \
                             (ownership UNKNOWN, not empty)",
                            String::from_utf8_lossy(&listed.stderr).trim()
                        ));
                        break;
                    }
                    Err(err) => {
                        failures.push(format!(
                            "could not list this seat's containers: {err} \
                             (ownership UNKNOWN, not empty)"
                        ));
                        break;
                    }
                }
            }

            // ONLY WHAT THIS INVOCATION ACQUIRED. After a failed create the name is not ours, and
            // removing by name would delete a resource somebody else owns.
            match self.network_state {
                Held::Acquired => match Self::docker(&["network", "rm", &self.network]) {
                    Ran::Ok(_) => {}
                    Ran::Failed(why) | Ran::Unavailable(why) => {
                        failures.push(format!("network rm {}: {why}", self.network));
                    }
                },
                Held::Uncertain => failures.push(format!(
                    "network {}: creation outcome unverified; left in place, NOT removed",
                    self.network
                )),
                Held::Proposed => {}
            }

            match self.workdir_state {
                Held::Acquired => {
                    if let Err(err) = std::fs::remove_dir_all(&self.workdir) {
                        if err.kind() != std::io::ErrorKind::NotFound {
                            failures.push(format!("workdir {}: {err}", self.workdir.display()));
                        }
                    }
                }
                Held::Uncertain => failures.push(format!(
                    "workdir {}: creation outcome unverified; left in place, NOT removed",
                    self.workdir.display()
                )),
                Held::Proposed => {}
            }

            // REPORTED, never discarded, and never via a macro that panics on a failed write.
            // A silent cleanup failure is how a leak becomes somebody else's flake.
            if !failures.is_empty() {
                Self::report(&format!(
                    "live scope {} cleanup failures: {}",
                    self.network,
                    failures.join("; ")
                ));
            }
        }
    }

    /// The ordered edge — the one the test above does NOT reach.
    ///
    /// A seller's deadline does not begin at [`prepare_launch`]. It arrives at
    /// [`run_agent_job_with_env`] inside an [`AgentRunTimeout::JobDeadline`] and is forwarded from
    /// there as `timeout.deadline_unix()`. That forwarding argument is the wiring a regression
    /// would break, and a test that enters at `prepare_launch` with its own `Some(deadline)`
    /// cannot see it break, because it supplies the value the mutation removes.
    ///
    /// So this enters at `run_agent_job_with_env` — the same function
    /// `delivery_orchestrator.rs` calls in production — and reads the labels a real daemon wrote
    /// through the production listing, parser and selection.
    ///
    /// **Why it observes mid-flight.** The containment is released when the run ends, so the
    /// labels must be read while the call is still in progress. `sh` never speaks ACP, so the
    /// call is going to fail; that failure is immaterial and deliberately unasserted, because
    /// containment is established BEFORE the agent handshake. Asserting on the run's result here
    /// would only prove `sh` is not an ACP agent.
    ///
    /// **Mutation control:** replace `timeout.deadline_unix()` with `None` at the
    /// `prepare_launch` call inside `run_agent_job_with_env`. The remaining window (60s) and the
    /// deadline (+24h) are a day apart, so the recorded stamp moves by nearly a day and the stamp
    /// assertion reds.
    #[cfg(feature = "acp")]
    #[tokio::test]
    #[ignore = "live: needs a docker daemon, MAXPLAYER_HOLDER_IMAGE and the netfilter sidecar image"]
    async fn a_seller_deadline_crosses_run_agent_job_with_env_into_the_daemon_label() {
        use crate::sandbox_netns::{
            cleanup_after_unix, list_owned_argv, parse_owned_listing, partition_owned, ROLE_HOLDER,
        };

        let image = std::env::var("MAXPLAYER_HOLDER_IMAGE").expect(
            "set MAXPLAYER_HOLDER_IMAGE to a job image — this test measures a real container and \
             has nothing to say without one",
        );
        let mut scope = LiveScope::new("edge");
        let seat = scope.seat.clone();
        let workdir = scope.workdir.clone();
        let job_id = job_id_of(&workdir);

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("a clock")
            .as_secs();
        let deadline = now + 86_400;
        let remaining = Duration::from_secs(60);

        let task_image = image.clone();
        let task_network = scope.network.clone();
        let task_seat = seat.clone();
        let task_workdir = workdir.clone();
        // The production launch future is NOT `Send`: `engine::run_job` takes
        // `sink: &mut dyn FnMut(RunEvent<'_>)`, so `tokio::spawn` will not accept it. Drive it on
        // its own thread with a current-thread runtime — the same construction the orchestrator
        // uses. Only plain owned values cross the boundary; the future is created and driven
        // entirely over there, which is what makes the non-`Send` sink a non-issue.
        let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel::<()>();
        let runner = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("a current-thread runtime");
            runtime.block_on(async move {
                let policy = SandboxPolicy::docker(DockerPolicy {
                    image: task_image,
                    forward_env: Vec::new(),
                    runtime: std::env::var("MAXPLAYER_RUNSC_RUNTIME").ok(),
                    network: Some(task_network),
                    proxy_ports: None,
                    file_credentials: Vec::new(),
                    dns_servers: Vec::new(),
                    container_delivery: None,
                mcp_tools: Vec::new(),
                });
                let identity = DeliveryAgentIdentity::for_seller(&task_seat);
                // EXACTLY what the orchestrator hands it: the remaining window AND the absolute
                // second the job ends at. Nothing on this path passes a deadline to
                // `prepare_launch` directly — that is the whole point of entering here.
                let timeout = AgentRunTimeout::JobDeadline {
                    remaining,
                    deadline_unix: deadline,
                };
                // Bound rather than passed as a temporary: the future is now pinned and polled
                // across statements, so its argv has to outlive the call expression.
                let command = ["sh".to_owned()];
                let launch = run_agent_job_with_env(
                    &command,
                    &policy,
                    "",
                    &task_workdir,
                    &identity,
                    timeout,
                    None,
                );
                tokio::pin!(launch);
                // The run's own result stays immaterial and unasserted — `sh` never speaks ACP.
                // What this adds is a way for teardown to STOP the thread promptly instead of
                // waiting out the remaining window while it holds up cleanup.
                tokio::select! {
                    _ = &mut launch => {}
                    _ = cancel_rx => {}
                }
            })
        });
        // From here the scope owns the thread on every exit path, including an unwind.
        scope.own_runner(runner, cancel_tx);

        let argv = list_owned_argv(&seat);
        let mut owned = Vec::new();
        for _ in 0..240 {
            let listed = std::process::Command::new(&argv[0])
                .args(&argv[1..])
                .output()
                .expect("docker ps must run");
            owned = parse_owned_listing(&String::from_utf8_lossy(&listed.stdout));
            if !owned.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        assert!(
            !owned.is_empty(),
            "run_agent_job_with_env must have created containers visible to the production \
             listing argv under this run's own seat"
        );

        let expected = cleanup_after_unix(deadline);
        let if_dropped = cleanup_after_unix(now + remaining.as_secs());
        assert_ne!(
            expected, if_dropped,
            "the control only means something while the two stamps differ"
        );
        for container in &owned {
            assert_eq!(
                container.cleanup_after,
                Some(expected),
                "the daemon recorded a stamp that is not this job's deadline plus the grace; \
                 {if_dropped} would mean run_agent_job_with_env stopped forwarding \
                 timeout.deadline_unix() into prepare_launch"
            );
        }

        let holder = owned
            .iter()
            .find(|container| container.role.as_deref() == Some(ROLE_HOLDER))
            .expect("the launch created a holder");
        assert_eq!(
            holder.holder_job.as_deref(),
            Some(job_id.as_str()),
            "a production holder names its job in the holder column"
        );
        assert_eq!(
            holder.helper_job, None,
            "and never wears the helper label — the shape the sweep must read per role"
        );

        let inside = partition_owned(&owned, &seat, deadline);
        assert!(
            !inside.removable.contains(&holder.id),
            "a holder inside its job's deadline is never removable: {inside:?}"
        );
        let past = partition_owned(&owned, &seat, expected);
        assert!(
            past.removable.contains(&holder.id),
            "past the deadline plus the grace the holder is swept: {past:?}"
        );

        // Cancel-and-join THROUGH THE SCOPE, so the success path uses the same ordering the
        // unwind path uses: the launch is stopped and joined before anything is torn down. When
        // an assertion above fails this line is never reached and `Drop` performs it instead.
        scope.finish_runner();
    }

    // The honest false, measured in a REAL container rather than argued from a Dockerfile.
    //
    // `#[ignore]` rather than an env-var early-return: a test that returns early when its
    // precondition is missing reports as PASSED, and a green that cannot go red is worth less than
    // no test. Ignored reports as ignored. Run it with:
    //
    // ```text
    // MAXPLAYER_PROBE_IMAGE=<image> cargo test -p maxplayer-core --features wallet \
    //   seller_exec::tests::the_probe_answers_from_inside_the_container -- --ignored --nocapture
    // ```
    //
    // TWO OPPOSING CONTROLS from one image, which is what makes either of them mean anything:
    // `node` must be PROVEN and `cargo` must be REFUSED. Without the positive control a probe that
    // always returned false would pass; without the negative one, a probe answering from the host —
    // where cargo does resolve — would pass. Only the pair separates them.
    #[test]
    #[ignore = "runs a real container; needs a docker daemon and MAXPLAYER_PROBE_IMAGE"]
    fn the_probe_answers_from_inside_the_container_not_from_the_host() {
        let image = std::env::var("MAXPLAYER_PROBE_IMAGE").expect(
            "set MAXPLAYER_PROBE_IMAGE to the sandbox image to probe — this test measures a real \
             container and has nothing to say without one",
        );
        let policy = SandboxPolicy::docker(DockerPolicy {
            image,
            forward_env: Vec::new(),
            runtime: None,
            network: None,
            proxy_ports: None,
            file_credentials: Vec::new(),
            mcp_tools: Vec::new(),
            dns_servers: Vec::new(),
            container_delivery: None,
        });

        // A REAL directory, for the reason `probe_launch_argv` refuses a missing one.
        let dir = ProbeDir::new("live");

        let executor = ProbeExecutor::for_policy(&policy, dir.path());
        let proves = |command: &[&str]| {
            let rendered = probe_launch_argv(&policy, &argv(command), dir.path())
                .expect("a docker policy renders a probe launch");
            probe_command_outcome(&rendered, dir.path(), CAPABILITY_PROBE_TIMEOUT, &executor)
                .expect("the probe must be measurable — a docker daemon is present for this test")
        };

        let (uid, gid) = job_identity();
        let node = proves(&["node", "--version"]);
        let cargo = proves(&["cargo", "--version"]);

        // Printed so the report can state WHICH identity answered, not merely that one did.
        println!("probed as uid={uid} gid={gid}: node={node} cargo={cargo}");
        assert!(
            node,
            "the positive control failed — a probe that proves nothing proves nothing about absence \
             either, so the cargo leg below would be meaningless"
        );
        assert!(
            !cargo,
            "cargo resolved, which means this answered from the HOST: the runtime image carries no \
             rust toolchain (#358), so a true here is the wrong-environment probe, not a capability"
        );
    }

    // RED-PROVE: the capability probe must be BOUNDED. Before #784 the probe called an unbounded
    // `.status()`, so a stuck `--version` or a docker launch with no answer would hang the seller on
    // the pre-advertise path — before it ever serves. The assertion is on ELAPSED TIME, not only the
    // returned variant: a `TimedOut` that arrives after the caller already waited forever is not a fix.
    #[test]
    fn a_capability_probe_that_never_returns_is_bounded_and_killed() {
        let dir = ProbeDir::new("bounded");
        let argv = argv(&["sleep", "60"]);
        let started = Instant::now();
        let outcome = probe_command_outcome(
            &argv,
            dir.path(),
            Duration::from_millis(300),
            &ProbeExecutor::PassThrough,
        );
        let elapsed = started.elapsed();

        assert!(
            matches!(outcome, Err(ProbeRunError::TimedOut { .. })),
            "a probe still running at its deadline must be a measurement FAILURE, never a silent \
             'not proven': {outcome:?}"
        );
        assert!(
            elapsed < Duration::from_secs(5),
            "the probe must RETURN at its deadline — waited {elapsed:?} for a 300ms bound"
        );
    }

    // The positive controls for the bound above: without them `probe_command_outcome` could return
    // `TimedOut`/`Ok(false)` unconditionally and the timeout test would still pass.
    #[test]
    fn a_bounded_probe_separates_success_absence_and_unmeasurable() {
        let dir = ProbeDir::new("separates");
        assert_eq!(
            probe_command_outcome(
                &argv(&["true"]),
                dir.path(),
                Duration::from_secs(10),
                &ProbeExecutor::PassThrough,
            )
            .ok(),
            Some(true),
            "a command that exits 0 is proven"
        );
        assert_eq!(
            probe_command_outcome(
                &argv(&["false"]),
                dir.path(),
                Duration::from_secs(10),
                &ProbeExecutor::PassThrough,
            )
            .ok(),
            Some(false),
            "a command that exits non-zero ran and is not proven — omit, do not error"
        );
        // Under a pass-through policy the probe program IS the target, so its absence is a clean
        // 'not proven', never an unmeasurable error.
        assert_eq!(
            probe_command_outcome(
                &argv(&["maxplayer-no-such-binary"]),
                dir.path(),
                Duration::from_secs(10),
                &ProbeExecutor::PassThrough,
            )
            .ok(),
            Some(false),
            "an absent bare probe binary is 'not proven' (Ok(false)), not a boot-failing error"
        );
        // Under docker the program is `docker`; a launcher that cannot spawn means the probe never
        // ran, which MUST be an error rather than a false 'not proven'. Simulated here with an absent
        // launcher name and a docker cleanup target.
        assert!(
            matches!(
                probe_command_outcome(
                    &argv(&["maxplayer-no-such-launcher"]),
                    dir.path(),
                    Duration::from_secs(10),
                    &ProbeExecutor::Docker {
                        container: "maxplayer-job-probe-x".to_owned(),
                    },
                ),
                Err(ProbeRunError::LauncherUnspawnable(_))
            ),
            "a docker launcher that cannot spawn is unmeasurable, never a silent 'no'"
        );
        // And the same for a LAUNCHER policy, which has no container at all. This is the case the
        // old nullable-container parameter could not represent: `None` meant pass-through, so an
        // unspawnable launcher was reported as a missing toolchain.
        assert!(
            matches!(
                probe_command_outcome(
                    &argv(&["maxplayer-no-such-launcher"]),
                    dir.path(),
                    Duration::from_secs(10),
                    &ProbeExecutor::Launcher,
                ),
                Err(ProbeRunError::LauncherUnspawnable(_))
            ),
            "a wrapped launcher that cannot spawn says NOTHING about the target it would have run"
        );
    }

    /// One exit status, as a finished process reports it.
    fn exited(code: i32) -> std::process::ExitStatus {
        std::os::unix::process::ExitStatusExt::from_raw(code << 8)
    }

    /// A status for a process KILLED BY `signal`, in the raw wait-status encoding: the signal number
    /// lives in the low seven bits, and `code()` on such a status is `None`.
    fn signalled(signal: i32) -> std::process::ExitStatus {
        std::os::unix::process::ExitStatusExt::from_raw(signal)
    }

    /// Write an executable shell stub at `path` and return its path.
    fn write_stub(path: PathBuf, script: &str) -> PathBuf {
        crate::test_exec::write_executable(&path, format!("#!/bin/sh\n{script}\n"));
        path
    }

    // ── Rocky blocker 2: an UNMEASURED failure must never be reported as an absent capability ──
    //
    // The old code turned EVERY pass-through spawn error into `Ok(false)`, so a seat that could not
    // spawn at all advertised the same shorter capability set as a seat that genuinely lacked the
    // tool. A buyer commits sats on that field and nothing downstream contradicts it.
    //
    // Each leg is a DIFFERENT cause with the same old symptom, and the last leg is the positive
    // control: without it, "never report absent" would be satisfied by never reporting absent at all.
    #[test]
    fn an_unmeasured_spawn_failure_is_never_reported_as_absent() {
        let dir = ProbeDir::new("unmeasured-spawn");

        assert!(
            matches!(
                probe_command_outcome(
                    &[],
                    dir.path(),
                    Duration::from_secs(10),
                    &ProbeExecutor::PassThrough,
                ),
                Err(ProbeRunError::EmptyArgv)
            ),
            "an argv we failed to BUILD measures nothing about the seat — it must not answer the \
             capability question"
        );

        // A target that EXISTS but is not executable. This is the case that makes `PermissionDenied`
        // unusable as an absence proof: an unsearchable workdir produces the identical error kind
        // with a perfectly good target, so the kind cannot tell the two apart.
        let not_executable = dir.path().join("not-executable");
        std::fs::write(&not_executable, "#!/bin/sh\ntrue\n").expect("write the target");
        assert!(
            matches!(
                probe_command_outcome(
                    &argv(&[not_executable.to_str().expect("utf8 path")]),
                    dir.path(),
                    Duration::from_secs(10),
                    &ProbeExecutor::PassThrough,
                ),
                Err(ProbeRunError::TargetUnspawnable(_))
            ),
            "a target that exists but cannot be executed is UNMEASURED — reporting it absent would \
             hide a misconfiguration behind a plausible capability set"
        );

        assert_eq!(
            probe_command_outcome(
                &argv(&["maxplayer-no-such-binary"]),
                dir.path(),
                Duration::from_secs(10),
                &ProbeExecutor::PassThrough,
            )
            .ok(),
            Some(false),
            "POSITIVE CONTROL: a genuinely absent target against a good workdir is still the honest \
             Ok(false). Without this leg the two assertions above would pass on a function that \
             errored unconditionally, and boot would fail on every seat."
        );
    }

    // The workdir confound, which is why `NotFound ⇒ absent` is not sufficient on its own.
    //
    // Measured with `Command::spawn` on this host, each against a positive control: a target that
    // resolves fine, spawned with a `current_dir` that does NOT EXIST, fails with `NotFound` — the
    // same kind as a genuinely missing binary. A workdir that is a FILE fails with `NotADirectory`.
    // So the one kind trusted to mean "absent" is counterfeited by a broken workdir, and would
    // silently shorten the capability set every time the probe workdir went missing.
    //
    // `probe_launch_argv` already refuses a missing workdir up front; this closes the window between
    // that check and the spawn, and it is the reason the check here runs BEFORE the kind is read.
    #[test]
    fn a_broken_probe_workdir_is_unmeasured_rather_than_absent() {
        let dir = ProbeDir::new("broken-workdir");

        let missing = dir.path().join("no-such-subdir");
        assert!(
            matches!(
                probe_command_outcome(
                    &argv(&["true"]),
                    &missing,
                    Duration::from_secs(10),
                    &ProbeExecutor::PassThrough,
                ),
                Err(ProbeRunError::WorkdirUnusable { .. })
            ),
            "a MISSING workdir fails with the same NotFound kind as an absent binary — it must be \
             diagnosed as the workdir, not as the capability"
        );

        let file_workdir = write_stub(dir.path().join("a-file"), "true");
        assert!(
            matches!(
                probe_command_outcome(
                    &argv(&["true"]),
                    &file_workdir,
                    Duration::from_secs(10),
                    &ProbeExecutor::PassThrough,
                ),
                Err(ProbeRunError::WorkdirUnusable { .. })
            ),
            "a workdir that is a FILE is equally unmeasured"
        );

        // The guard is checked for every executor, so a broken workdir under docker is diagnosed as
        // the workdir rather than as a missing `docker` — an operator sent to check their daemon for
        // a directory problem looks in the wrong place entirely.
        assert!(
            matches!(
                probe_command_outcome(
                    &argv(&["maxplayer-no-such-launcher"]),
                    &missing,
                    Duration::from_secs(10),
                    &ProbeExecutor::Docker {
                        container: "maxplayer-job-probe-x".to_owned(),
                    },
                ),
                Err(ProbeRunError::WorkdirUnusable { .. })
            ),
            "the workdir is the more specific diagnosis, and it is checked first under every executor"
        );

        assert_eq!(
            probe_command_outcome(
                &argv(&["true"]),
                dir.path(),
                Duration::from_secs(10),
                &ProbeExecutor::PassThrough,
            )
            .ok(),
            Some(true),
            "POSITIVE CONTROL: the same probe against a GOOD workdir still proves the capability"
        );
    }

    // A signal kill is where the old code turned an environment failure into "absent", and it is NOT
    // in the spawn arm: the child spawns fine and then dies, so the status is what has to carry it.
    // An OOM-killed `cargo` is the motivating case — the seat drops `rust` and looks like a stock
    // image, with nothing in the result to say a measurement never completed.
    //
    // Asserted under all three executors because the old reading was shared by all three.
    #[test]
    fn a_signal_killed_probe_is_unmeasured_under_every_executor() {
        for executor in [
            ProbeExecutor::PassThrough,
            ProbeExecutor::Launcher,
            ProbeExecutor::Docker {
                container: "maxplayer-job-probe-x".to_owned(),
            },
        ] {
            assert!(
                matches!(
                    executor.classify(signalled(9)),
                    Err(ProbeRunError::KilledBySignal { signal: 9 })
                ),
                "a probe killed by a signal never reported for itself, so {executor:?} must refuse \
                 to answer rather than call the capability absent"
            );
            assert_eq!(
                executor.classify(exited(0)).ok(),
                Some(true),
                "POSITIVE CONTROL for {executor:?}: it can still prove a capability, so the leg \
                 above is not passing on an executor that errors unconditionally"
            );
            assert_eq!(
                executor.classify(exited(1)).ok(),
                Some(false),
                "and an ordinary non-zero exit is still the honest absent for {executor:?} — the \
                 signal check must not have swallowed the real negative"
            );
        }
    }

    // Rocky's cleanup FEED-PATH proof. `settle_probe` decides correctly in isolation, but nothing
    // proved `probe_command_outcome` actually HANDS it a cleanup failure — and real docker cannot
    // stage one, because `docker rm -f` is idempotent (measured here: exit 0 for an absent container
    // and for a syntactically invalid name alike). So the removal argv is pointed at a stub CLI and
    // both directions are driven through the real runner.
    #[test]
    fn a_cleanup_failure_travels_out_of_the_probe_runner() {
        let dir = ProbeDir::new("cleanup-feed");
        let container = "maxplayer-job-probe-feed";
        let receipt = dir.path().join("removed.txt");
        let failing_rm = write_stub(dir.path().join("rm-fails"), "exit 1");
        let working_rm = write_stub(
            dir.path().join("rm-works"),
            &format!("printf '%s' \"$1\" > {}", receipt.display()),
        );
        let executor = ProbeExecutor::Docker {
            container: container.to_owned(),
        };
        let stub_cleanup = |program: &PathBuf| {
            let program = program.clone();
            move |name: &str| vec![program.to_string_lossy().into_owned(), name.to_owned()]
        };

        // The probe itself SUCCEEDS here. That is the whole point: a cleanup failure has to be able
        // to fail a probe that otherwise passed, or residue silently poisons every token after it.
        let failed = probe_command_outcome_with(
            &argv(&["true"]),
            dir.path(),
            Duration::from_secs(10),
            &executor,
            stub_cleanup(&failing_rm),
        );
        assert!(
            matches!(
                &failed,
                Err(ProbeRunError::CleanupFailed { container: named, .. }) if named == container
            ),
            "a removal that genuinely fails must travel out of the runner as CleanupFailed naming \
             the survivor, not be discarded on the way: {failed:?}"
        );

        // The other direction, and it is BEHAVIOURAL rather than a bare `Ok(true)`: the stub records
        // the argument it was handed, so this proves the runner asked for the RIGHT container to be
        // removed. A cleanup that silently removed nothing would leave the same zero-residue result.
        let cleaned = probe_command_outcome_with(
            &argv(&["true"]),
            dir.path(),
            Duration::from_secs(10),
            &executor,
            stub_cleanup(&working_rm),
        );
        assert_eq!(
            cleaned.ok(),
            Some(true),
            "POSITIVE CONTROL: a probe whose cleanup succeeds still proves the capability"
        );
        assert_eq!(
            std::fs::read_to_string(&receipt).ok().as_deref(),
            Some(container),
            "the runner must have asked for THIS container by name — a zero-residue result with no \
             removal attempted is indistinguishable from a correct one without this assertion"
        );
    }

    // The classification Rocky's blocker 3 is about, asserted as the PAIR that makes it meaningful.
    //
    // Docker exit 125 is docker's own failure — an unreachable daemon, a missing image, a name
    // collision with a container an earlier probe left behind. The target never ran, so 125 cannot
    // answer the capability question and must refuse to. Every OTHER non-zero code belongs to the
    // command inside the container and is a real "absent".
    //
    // The discriminator is the EXECUTOR, not the code, which is why one status is asserted under
    // both. Under a host executor 125 is just a number a program chose to exit with, and reporting
    // it as unmeasurable there would fail boot on a toolchain that merely said no.
    #[test]
    fn only_docker_reads_125_as_a_runtime_failure() {
        let docker = ProbeExecutor::Docker {
            container: "maxplayer-job-probe-x".to_owned(),
        };

        assert!(
            matches!(
                docker.classify(exited(DOCKER_CLI_FAILURE)),
                Err(ProbeRunError::RuntimeFailure { code: 125 })
            ),
            "docker's own failure must refuse to answer, never report the capability absent"
        );
        assert_eq!(
            docker.classify(exited(127)).ok(),
            Some(false),
            "127 is the command not found INSIDE the container — the probe ran, and the honest \
             answer is absent"
        );
        assert_eq!(
            docker.classify(exited(0)).ok(),
            Some(true),
            "POSITIVE CONTROL: a docker probe can still prove a capability, or the two legs above \
             would hold for an executor that never answers true"
        );

        // The same status, the other executor. This is the whole claim: the number means nothing on
        // its own.
        assert_eq!(
            ProbeExecutor::PassThrough.classify(exited(DOCKER_CLI_FAILURE)).ok(),
            Some(false),
            "125 from a host probe is the TARGET's exit code and means absent — treating it as \
             unmeasurable would fail boot on a toolchain that simply said no"
        );
        assert_eq!(
            ProbeExecutor::Launcher.classify(exited(DOCKER_CLI_FAILURE)).ok(),
            Some(false)
        );
    }

    // A probe that RAN and PROVED a capability must still fail if its container survives.
    //
    // This is the compounding Rocky named, and it is why the removal is not best-effort: the
    // container name is deterministic per workdir, so residue does not sit still. The next token's
    // run collides with the survivor, docker refuses it with 125, and — before the classification
    // above — that read as "absent". One failed `rm` could therefore prove `node` and then silently
    // lose `python` and `rust`, leaving a seat that looks like a stock image.
    //
    // ⚠ WHY THIS IS ASSERTED ON `settle_probe` AND NOT THROUGH A REAL RUN: `docker rm -f` is
    // IDEMPOTENT — it exits 0 for a container that is not there. So the removal that is easy to
    // stage is the one that SUCCEEDS, and a test built on an absent container would assert the
    // failure branch while never entering it. A genuinely undeletable container is not something a
    // unit test can arrange. The decision is therefore made in one place and driven directly.
    #[test]
    fn a_probe_whose_container_survives_is_not_reported_as_proven() {
        let failed = settle_probe(
            Ok(true),
            Some("`docker rm -f` exited non-zero".to_owned()),
            Some("maxplayer-job-probe-x"),
        );
        assert!(
            matches!(
                &failed,
                Err(ProbeRunError::CleanupFailed { container, .. })
                    if container == "maxplayer-job-probe-x"
            ),
            "a PROVEN probe whose container survived must be an ERROR — reporting Ok(true) hands \
             back one token and poisons every token after it, because the next run collides with \
             the survivor and reads as absent: {failed:?}"
        );

        // POSITIVE CONTROL: the same proven outcome with a clean removal is proven. Without it the
        // assertion above would hold for a function that failed unconditionally.
        assert_eq!(
            settle_probe(Ok(true), None, Some("maxplayer-job-probe-x")).ok(),
            Some(true),
            "a probe that ran and cleaned up is proven"
        );
        assert_eq!(
            settle_probe(Ok(false), None, None).ok(),
            Some(false),
            "and an honest absence still passes through as absence, not as an error"
        );
    }

    // A probe that never ran reports THAT, not the cleanup that could not follow it.
    //
    // Both failures are live on this path at once — a docker that exits 125 created no container, so
    // a removal may fail behind it — and the operator needs the cause, not the consequence. "check
    // your daemon and your image" is actionable; "the container could not be removed" sends them
    // looking for a container that never existed.
    #[test]
    fn the_probes_own_failure_outranks_the_cleanup_it_caused() {
        let outcome = settle_probe(
            Err(ProbeRunError::RuntimeFailure {
                code: DOCKER_CLI_FAILURE,
            }),
            Some("`docker rm -f` exited non-zero".to_owned()),
            Some("maxplayer-job-probe-y"),
        );
        assert!(
            matches!(outcome, Err(ProbeRunError::RuntimeFailure { code: 125 })),
            "the runtime failure is the CAUSE and the cleanup failure is its consequence: {outcome:?}"
        );
    }

    // And the runtime-failure classification through the REAL spawn path, not only through
    // `classify`: a command that exits 125 under a docker executor must come back unmeasurable.
    //
    // `sh -c 'exit 125'` stands in for `docker run` refusing to start. The cleanup that follows is
    // the real `docker rm -f`, which succeeds or fails depending on this host — and either way the
    // probe's own error is what surfaces, which is the precedence rule above holding end to end.
    #[test]
    fn a_runtime_failure_survives_the_whole_probe_path() {
        let dir = ProbeDir::new("runtime-fail");
        let outcome = probe_command_outcome(
            &argv(&["sh", "-c", "exit 125"]),
            dir.path(),
            Duration::from_secs(10),
            &ProbeExecutor::Docker {
                container: "maxplayer-no-such-container-y".to_owned(),
            },
        );
        assert!(
            matches!(outcome, Err(ProbeRunError::RuntimeFailure { code: 125 })),
            "125 under a docker executor is unmeasurable all the way out of the runner: {outcome:?}"
        );

        // POSITIVE CONTROL: the identical exit code under a host executor is a plain absence.
        assert_eq!(
            probe_command_outcome(
                &argv(&["sh", "-c", "exit 125"]),
                dir.path(),
                Duration::from_secs(10),
                &ProbeExecutor::PassThrough,
            )
            .ok(),
            Some(false),
            "the executor is the discriminator, not the number"
        );
    }

    // A launcher policy resolves to the LAUNCHER executor, and an empty launcher argv to
    // pass-through.
    //
    // The second half is the one worth a test. `[sandbox] mode = "launcher"` with no `launcher`
    // array is documented pass-through, so reading the MODE rather than the argv would classify the
    // exact configuration an operator writes when they turn a launcher off — and then report a
    // missing toolchain as an unmeasurable probe, failing boot on a seat that is merely bare.
    #[test]
    fn an_empty_launcher_argv_is_pass_through_not_a_launcher() {
        let dir = ProbeDir::new("executor-kind");

        assert_eq!(
            ProbeExecutor::for_policy(&SandboxPolicy::passthrough(), dir.path()),
            ProbeExecutor::PassThrough
        );

        let empty = SandboxPolicy::from_config(Some(&crate::home::SandboxConfig {
            mode: crate::home::SandboxMode::Launcher,
            ..Default::default()
        }))
        .expect("a launcher policy with no launcher argv is pass-through, not an error");
        assert_eq!(
            ProbeExecutor::for_policy(&empty, dir.path()),
            ProbeExecutor::PassThrough,
            "launcher mode with an EMPTY argv spawns the target directly, so a spawn failure there \
             really is the target's absence"
        );

        let wrapped = SandboxPolicy::from_config(Some(&crate::home::SandboxConfig {
            mode: crate::home::SandboxMode::Launcher,
            launcher: vec!["env".to_owned()],
            ..Default::default()
        }))
        .expect("a launcher policy resolves");
        assert_eq!(
            ProbeExecutor::for_policy(&wrapped, dir.path()),
            ProbeExecutor::Launcher,
            "POSITIVE CONTROL: a real launcher argv must NOT read as pass-through, or the two \
             assertions above would hold for a function that returns PassThrough unconditionally"
        );
    }

    // RED-PROVE for the probe cwd: a host or launcher probe must run in the JOB's workdir, not
    // wherever the daemon happens to sit. Docker hides this — `-w` sets the container's cwd, so a
    // docker probe answers correctly even when the host child inherits the daemon's directory — and
    // that is exactly why the proof has to be built on a NON-docker policy.
    //
    // The probe command is a RELATIVE-path predicate, which is the only kind that can tell the two
    // directories apart: `test -f probe-marker` resolves against the child's cwd and nothing else.
    //
    // TWO OPPOSING CONTROLS, for the same reason the real-docker pair has them: the marker must be
    // FOUND in the directory we supply and MISSED in one we do not. Without the negative leg, a child
    // that ignored our cwd entirely and inherited the daemon's would still pass whenever the daemon
    // happened to sit somewhere with no marker — a green that cannot go red.
    #[test]
    fn a_probe_runs_in_the_supplied_workdir_not_the_daemon_cwd() {
        let supplied = ProbeDir::new("cwd-supplied");
        let other = ProbeDir::new("cwd-other");
        std::fs::write(supplied.path().join("probe-marker"), b"x").expect("plant the marker");

        let looks_for_marker = argv(&["test", "-f", "probe-marker"]);

        assert_eq!(
            probe_command_outcome(
                &looks_for_marker,
                supplied.path(),
                Duration::from_secs(10),
                &ProbeExecutor::PassThrough,
            )
            .ok(),
            Some(true),
            "the probe must run IN the supplied workdir — a relative path that exists there did not \
             resolve, so the child ran somewhere else"
        );
        assert_eq!(
            probe_command_outcome(
                &looks_for_marker,
                other.path(),
                Duration::from_secs(10),
                &ProbeExecutor::PassThrough,
            )
            .ok(),
            Some(false),
            "the negative control failed: the same argv answered true from a directory with NO \
             marker, which means the cwd we pass is not the cwd the child gets"
        );
    }

    // Point ② of #784's required shape: the probe workdir is under the seller-jobs root, UNIQUE across
    // seats and boots, and removed on drop by RAII — not by a caller that must remember.
    #[test]
    fn the_probe_workdir_is_unique_under_seller_jobs_and_removed_on_drop() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!("mp-probe-home-{}-{nanos}", std::process::id()));
        let home = crate::home::bootstrap(&root).expect("bootstrap a test home");

        let first_path;
        let second_path;
        {
            let first = ProbeWorkdir::create(&home).expect("create the first probe workdir");
            let second = ProbeWorkdir::create(&home).expect("create the second probe workdir");
            first_path = first.path().to_path_buf();
            second_path = second.path().to_path_buf();

            assert!(first.path().is_dir(), "the probe workdir must exist while held");
            assert!(second.path().is_dir(), "the probe workdir must exist while held");
            assert_ne!(
                first.path(),
                second.path(),
                "two probe workdirs must not collide — the leaf also names the docker container"
            );
            for path in [first.path(), second.path()] {
                assert_eq!(
                    path.parent().and_then(|p| p.file_name()).and_then(|n| n.to_str()),
                    Some("seller-jobs"),
                    "the probe workdir must live under the seller-jobs root, where jobs run: {path:?}"
                );
            }
        }
        assert!(!first_path.exists(), "drop must remove the probe workdir: {first_path:?}");
        assert!(!second_path.exists(), "drop must remove the probe workdir: {second_path:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    // RED-PROVE: the job container must NOT carry `--rm`.
    //
    // `--rm` removes on container EXIT, so on a job that SUCCEEDS docker deletes the container before
    // `capture_then_remove` can read it. Capture fails, removal reports success, and `evidence_lost()`
    // is true by definition — on the happy path, every run. `capture_then_remove` documents that
    // evidence comes first and "the order is the whole point"; `--rm` is the single flag that makes
    // that order unenforceable from outside the process.
    //
    // Removal is owned by `capture_then_remove` and by `JobContainer`'s `Drop` fallback, both of which
    // remove BY NAME after capturing — so `--name` is asserted here too. Without it nothing downstream
    // can address THIS container, and dropping `--rm` really would leak.
    #[test]
    fn docker_policy_keeps_the_container_alive_for_its_own_diagnostics() {
        let policy = SandboxPolicy::docker(DockerPolicy {
            image: "maxplayer-sandbox:latest".into(),
            forward_env: Vec::new(),
            runtime: None,
            network: None,
            proxy_ports: None,
            file_credentials: Vec::new(),
            mcp_tools: Vec::new(),
            dns_servers: Vec::new(),
            container_delivery: None,
        });
        let launch = policy
            .launch(&argv(&["claude-agent-acp"]), &job(Path::new("/w"), &[]))
            .expect("command");

        assert!(
            !launch.args.iter().any(|a| a == "--rm"),
            "`--rm` deletes the container on exit, which on a PASSING job destroys the diagnostics \
             `capture_then_remove` exists to save: {:?}",
            launch.args
        );
        // Positive control: without a deterministic name, removing `--rm` would be a real leak rather
        // than a deferred, attributable removal. An assertion that only forbids `--rm` cannot see that.
        assert!(
            launch.args.iter().any(|a| a == "--name"),
            "the container must stay addressable by name so capture and removal can target THIS one: \
             {:?}",
            launch.args
        );
    }

    // The container runs a STRANGER'S code, and two docker defaults are wrong for that. Measured
    // against a live daemon: without `--security-opt no-new-privileges` the container reports
    // `NoNewPrivs: 0`, and `node:22-bookworm-slim` ships 8 setuid-root binaries (su, mount, umount
    // among them) — so a job may attempt to become container-root. Without `--init`, PID 1 is the
    // adapter itself (a node process that never reaps), so a job's subprocesses accumulate as
    // zombies; with it PID 1 is `docker-init`.
    //
    // Neither changes what the job can reach OUTSIDE the container — the host tree is unmounted
    // either way — so this pins hardening, not the containment claim, which
    // `docker_policy_mounts_only_the_job_workdir` owns.
    #[test]
    fn docker_policy_hardens_against_the_strangers_code_it_runs() {
        let policy = SandboxPolicy::docker(DockerPolicy {
            image: "maxplayer-sandbox:latest".into(),
            forward_env: Vec::new(),
            runtime: None,
            network: None,
            proxy_ports: None,
            file_credentials: Vec::new(),
            mcp_tools: Vec::new(),
            dns_servers: Vec::new(),
            container_delivery: None,
        });
        let launch = policy
            .launch(&argv(&["claude-agent-acp"]), &job(Path::new("/w"), &[]))
            .expect("command");

        assert!(
            windowed(&launch.args, &["--security-opt", "no-new-privileges"]),
            "a setuid-root binary in the image must not be a route to container-root: {:?}",
            launch.args
        );
        assert!(
            windowed(&launch.args, &["--cap-drop", "ALL"]),
            "the bounding capability set must be empty, so no capability can be regained: {:?}",
            launch.args
        );
        assert!(
            launch.args.iter().any(|a| a == "--init"),
            "PID 1 must reap, or a job's subprocesses pile up as zombies: {:?}",
            launch.args
        );
        // Both must precede the image, or docker reads them as arguments to the agent command.
        let image_at = launch
            .args
            .iter()
            .position(|a| a == "maxplayer-sandbox:latest")
            .expect("the image is in the argv");
        let init_at = launch.args.iter().position(|a| a == "--init").expect("--init");
        let secopt_at = launch
            .args
            .iter()
            .position(|a| a == "--security-opt")
            .expect("--security-opt");
        assert!(
            init_at < image_at && secopt_at < image_at,
            "hardening flags after the image would be passed to the agent, not to docker: {:?}",
            launch.args
        );
    }

    // A job container that nothing can address is a job container nothing can capture. `docker run`
    // without `--name`, `--label` or `--cidfile` yields a handle only on stdout of a `-d` run — and
    // this run is `-i`, so there is no id to read. The launch must therefore carry a DETERMINISTIC
    // name derived from the job, exactly as the netns holder does (`maxplayer-netns-{job_id}`), so a
    // leaked container can be attributed to its job instead of merely noticed.
    //
    // Both must precede the image, or docker reads them as arguments to the agent command.
    #[test]
    fn job_container_carries_a_deterministic_name_and_label() {
        let policy = SandboxPolicy::docker(DockerPolicy {
            image: "maxplayer-sandbox:latest".into(),
            forward_env: Vec::new(),
            runtime: None,
            network: None,
            proxy_ports: None,
            file_credentials: Vec::new(),
            mcp_tools: Vec::new(),
            dns_servers: Vec::new(),
            container_delivery: None,
        });
        let launch = policy
            .launch(&argv(&["claude-agent-acp"]), &job(Path::new("/w"), &[]))
            .expect("command");

        assert!(
            windowed(&launch.args, &["--name", "maxplayer-job-w"]),
            "the job container must be addressable by a deterministic name, or nothing can capture \
             its diagnostics before removing it: {:?}",
            launch.args
        );
        assert!(
            windowed(&launch.args, &["--label", "ai.maxplayer.job=w"]),
            "the job container must carry a job label, so a leaked one can be attributed: {:?}",
            launch.args
        );
        let image_at = launch
            .args
            .iter()
            .position(|a| a == "maxplayer-sandbox:latest")
            .expect("the image is in the argv");
        let name_at = launch.args.iter().position(|a| a == "--name").expect("--name");
        let label_at = launch.args.iter().position(|a| a == "--label").expect("--label");
        assert!(
            name_at < image_at && label_at < image_at,
            "an addressing flag after the image would be passed to the agent, not to docker: {:?}",
            launch.args
        );
    }

    // ---- failed-job cleanup and evidence capture ----

    static NEXT_CAPTURE_DIR: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    fn capture_dir(label: &str) -> PathBuf {
        let id = NEXT_CAPTURE_DIR.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "maxplayer-capture-{label}-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    /// A `docker` stand-in that RECORDS what it was asked to do, in order.
    ///
    /// The sequencing property here cannot be checked by reading the source: block order in a
    /// function is not evidence that execution followed it. So the calls are recorded and the order
    /// asserted on what actually ran. `fail_on` makes one verb fail, for the capture-failure case.
    struct RecordingDocker {
        /// The first word after `docker` for each call, in call order.
        verbs: Vec<String>,
        /// Whether the capture files existed on disk at the instant `rm` was requested. `None` until
        /// `rm` is asked for. This is the real ordering evidence: argv order alone would not prove the
        /// bytes had landed.
        files_present_at_removal: Option<bool>,
        /// The directory capture writes into, so the check above can look for the files.
        dir: PathBuf,
        /// A verb that returns an error instead of output.
        fail_on: Option<&'static str>,
        /// Output handed back for `logs`, so a test can plant a credential in it.
        logs_output: String,
        /// The state `inspect` reports, so a run that SUCCEEDED can be modelled and not just one
        /// that was killed. A capture path that is only ever exercised on failures is a capture path
        /// whose happy case nobody has looked at.
        inspect_output: String,
        /// Whether the container is already GONE: docker resolves the name to nothing, and every
        /// command that addresses it fails the way docker fails for a name it cannot find.
        ///
        /// ⚠ **This is the state a fake must be able to reach, and the reason is a defect that
        /// survived nine red-proven assertions.** Red-proving shows that an ASSERTION can fail. It
        /// says nothing about whether the FAKE is faithful — and a fake whose `inspect` always
        /// succeeds cannot fail any test about what happens when there is nothing left to inspect.
        /// `--rm` on the job container was exactly that shape: it deleted every SUCCESSFUL job's
        /// container before capture could read it, and no assertion here could express the state, so
        /// they all passed. The flag is forbidden now
        /// (`docker_policy_keeps_the_container_alive_for_its_own_diagnostics`), but a container can
        /// still be gone for reasons this module does not control — an operator removed it, the
        /// daemon restarted, `docker run` failed after the guard adopted the name.
        container_absent: bool,
    }

    impl RecordingDocker {
        fn new(dir: &Path) -> Self {
            Self {
                verbs: Vec::new(),
                files_present_at_removal: None,
                dir: dir.to_path_buf(),
                fail_on: None,
                logs_output: "job line one\njob line two".into(),
                inspect_output: "status=exited exit_code=137 oom_killed=false".into(),
                container_absent: false,
            }
        }
    }

    impl DockerCli for RecordingDocker {
        fn run(&mut self, argv: &[String]) -> Result<String, String> {
            let verb = argv.get(1).cloned().unwrap_or_default();
            if verb == "rm" {
                self.files_present_at_removal =
                    Some(self.dir.join("inspect.txt").exists() && self.dir.join("logs.txt").exists());
            }
            self.verbs.push(verb.clone());
            if self.fail_on == Some(verb.as_str()) {
                return Err(format!("{verb} refused"));
            }
            if self.container_absent {
                let target = argv.last().cloned().unwrap_or_default();
                return match verb.as_str() {
                    // `rm --force` against a name that resolves to nothing is modelled as SUCCESS,
                    // and that is the PESSIMISTIC choice deliberately: a succeeding removal paired
                    // with a failed capture is the definition of `evidence_lost`, so this fake
                    // produces the alarm rather than swallowing it. ⚠ Not measured against a live
                    // daemon — pinning docker's real exit code would mean running a destructive verb
                    // for a claim nothing below rests on, so the tests assert their own precondition
                    // (`removal.is_ok()`) instead of assuming this.
                    "rm" => Ok(String::new()),
                    _ => Err(format!("Error response from daemon: No such container: {target}")),
                };
            }
            match verb.as_str() {
                "logs" => Ok(self.logs_output.clone()),
                "inspect" => Ok(self.inspect_output.clone()),
                _ => Ok(String::new()),
            }
        }
    }

    // THE ordering property, and the one the whole task exists for: the evidence must be on disk
    // BEFORE the container is removed. A timeout is the case that matters — the driver kills the
    // `docker run` client, `--rm` never fires, the container survives, and whatever removes it next
    // takes `docker logs` and `docker inspect` with it.
    //
    // Asserted on RECORDED calls, not on block order: the fake reports whether the capture files
    // existed at the instant `rm` was asked for, so a reordering that still "looks" evidence-first in
    // source would fail here.
    #[test]
    fn capture_is_written_before_the_container_is_removed() {
        let dir = capture_dir("order");
        let mut cli = RecordingDocker::new(&dir);
        let report = capture_then_remove(&mut cli, "maxplayer-job-j1", &dir, None, &[]);

        assert!(
            matches!(report.capture, CaptureOutcome::Written(_)),
            "capture: {:?}",
            report.capture
        );
        assert!(report.removal.is_ok(), "removal: {:?}", report.removal);
        let rm_at = cli.verbs.iter().position(|v| v == "rm").expect("rm was issued");
        let inspect_at = cli.verbs.iter().position(|v| v == "inspect").expect("inspect was issued");
        let logs_at = cli.verbs.iter().position(|v| v == "logs").expect("logs were read");
        assert!(
            inspect_at < rm_at && logs_at < rm_at,
            "every capture call must precede the removal: {:?}",
            cli.verbs
        );
        assert_eq!(
            cli.files_present_at_removal,
            Some(true),
            "the capture files must already be on disk when removal is requested, not merely \
             requested earlier: {:?}",
            cli.verbs
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // A capture that fails must not read as a clean cleanup. The container is still removed — leaving
    // it would leak a running container AND collide with the next attempt on this job id — so the
    // only protection against a silent orphan is that the two legs are reported separately and the bad
    // pair is nameable.
    #[test]
    fn a_capture_failure_is_reported_and_never_a_silent_orphan() {
        let dir = capture_dir("failed");
        let mut cli = RecordingDocker::new(&dir);
        cli.fail_on = Some("inspect");
        let report = capture_then_remove(&mut cli, "maxplayer-job-j2", &dir, None, &[]);

        assert!(
            matches!(report.capture, CaptureOutcome::Failed(_)),
            "a failed inspect must be reported as a capture FAILURE — not swallowed, and not as the \
             policy skip that means nothing was ever going to be captured: {:?}",
            report.capture
        );
        assert!(
            report.removal.is_ok(),
            "removal must still be attempted, or one failure becomes two: {:?}",
            report.removal
        );
        assert!(
            cli.verbs.iter().any(|v| v == "rm"),
            "the container must still be removed: {:?}",
            cli.verbs
        );
        assert!(
            report.evidence_lost(),
            "container removed with no evidence saved is the one state a caller must be able to \
             SEE, rather than infer from two fields"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // A self-probe's container is REMOVED, and nothing is written.
    //
    // The probe is the most frequent run on the node — every harness at boot, up to three attempts,
    // and again on every re-probe — and `seller_node::run::mint_probe_identity` stamps the clock into
    // its directory label, so every one of them is a NEW job id. Capturing each would add a directory
    // under `seller-diagnostics/` that nothing ever prunes: the probe's own cleanup removes its
    // WORKDIR, and the diagnostics directory is a deliberate sibling of that, out of the container's
    // reach.
    //
    // What is NOT given up is the removal. The leak this module exists to close — a driver shutdown
    // kills the `docker run` client while the container keeps running — is not specific to awarded
    // jobs, and an abandoned probe container leaks in exactly the same way.
    #[test]
    fn a_probe_is_removed_without_capture_and_writes_nothing() {
        assert_eq!(
            cleanup_policy(AgentRunTimeout::HarnessProbe(Duration::from_secs(120))),
            CleanupPolicy::RemoveOnly,
            "a self-probe's diagnostics are not worth a directory per run in a tree nothing prunes"
        );

        let dir = capture_dir("probe");
        let mut cli = RecordingDocker::new(&dir);
        let report = remove_only(&mut cli, "maxplayer-job-probe-0-0-1700000000", CAPTURE_SKIPPED_PROBE);

        assert!(
            report.removal.is_ok(),
            "the container must still be removed: {:?}",
            report.removal
        );
        assert_eq!(
            cli.verbs,
            vec!["rm".to_string()],
            "remove-only must issue the removal and NOTHING else — an inspect or a logs read here is \
             the capture this policy exists to skip: {:?}",
            cli.verbs
        );
        match &report.capture {
            CaptureOutcome::SkippedByPolicy(reason) => assert_eq!(
                *reason, CAPTURE_SKIPPED_PROBE,
                "the skip must carry the probe marker — it is what an operator greps for when a run \
                 has no diagnostics"
            ),
            other => panic!("a probe must report a deliberate skip, not {other:?}"),
        }
        assert!(
            !report.evidence_lost(),
            "a deliberate skip must not fire the one alarm that means real evidence was destroyed: \
             an alarm that fires on every probe is one nobody still reads when it matters"
        );
        assert!(
            !dir.exists(),
            "remove-only must create no diagnostics directory at all, because an empty directory per \
             probe accumulates exactly as fast as a full one: {}",
            dir.display()
        );
        assert_ne!(
            CAPTURE_SKIPPED_PROBE, CAPTURE_SKIPPED_MARKER,
            "a policy skip and a Drop fallback firing are opposite findings and must stay greppable \
             apart"
        );
    }

    // An AWARDED job captures on both exits — the failing one and the passing one.
    //
    // The failing exit is the one everybody remembers to test. The passing one is where this path has
    // been wrong before: a container that has exited is still inspectable and its logs are still
    // readable, so a successful job's evidence IS available — unless something deletes the container
    // the moment it exits, which is what `--rm` did and why
    // `docker_policy_keeps_the_container_alive_for_its_own_diagnostics` now forbids it.
    #[test]
    fn an_awarded_job_captures_on_both_a_successful_and_a_failed_exit() {
        assert_eq!(
            cleanup_policy(AgentRunTimeout::JobDeadline {
                remaining: Duration::from_secs(60),
                deadline_unix: 1_000
            }),
            CleanupPolicy::CaptureThenRemove,
            "an awarded job's diagnostics are the ones a refund argument gets made from"
        );

        for (label, state) in [
            ("passed", "status=exited exit_code=0 oom_killed=false"),
            ("failed", "status=exited exit_code=137 oom_killed=true"),
        ] {
            let dir = capture_dir(&format!("awarded-{label}"));
            let mut cli = RecordingDocker::new(&dir);
            cli.inspect_output = state.into();
            let report = capture_then_remove(&mut cli, "maxplayer-job-a1", &dir, None, &[]);

            match &report.capture {
                CaptureOutcome::Written(at) => assert_eq!(at, &dir),
                other => panic!("an awarded job must capture on the {label} exit, got {other:?}"),
            }
            let inspect = std::fs::read_to_string(dir.join("inspect.txt")).expect("inspect.txt");
            assert_eq!(
                inspect, state,
                "the captured state must be THIS run's, not a constant the fake returns whatever it \
                 is asked"
            );
            assert!(
                dir.join("logs.txt").exists(),
                "the container's own output is the other half of the evidence"
            );
            assert!(report.removal.is_ok(), "removal: {:?}", report.removal);
            assert!(
                !report.evidence_lost(),
                "captured and removed is the good pair, on the {label} exit as much as the other"
            );
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    // Repeated probes leave the diagnostics tree EMPTY — with a denominator.
    //
    // The test above proves one probe writes nothing. This proves the property that matters on a node
    // that stays up for weeks: it does not ACCUMULATE. The denominator is stated because "no
    // directories" produced by a loop that silently ran zero times reads identically to the real
    // thing.
    #[test]
    fn repeated_probes_do_not_grow_the_diagnostics_tree() {
        const PROBES: usize = 25;
        let root = capture_dir("probe-tree");
        std::fs::create_dir_all(&root).expect("a tree to watch");

        let mut removed = 0usize;
        for i in 0..PROBES {
            // A FRESH job id per probe, exactly as `mint_probe_identity` mints one. Reusing a single
            // id would collapse the growth mechanism this is here to catch.
            let job_id = format!("probe-0-0-{}", 1_700_000_000u64 + i as u64);
            let dir = root.join(&job_id);
            let name = job_container_name(&job_id);
            let mut cli = RecordingDocker::new(&dir);
            // Routed through the POLICY, in the same shape as the production call site, so this
            // measures the consequence of the decision rather than the behaviour of one branch of it.
            // Calling `remove_only` directly here would still pass if probes were re-routed to
            // capture tomorrow.
            let report = match cleanup_policy(AgentRunTimeout::HarnessProbe(Duration::from_secs(120))) {
                CleanupPolicy::RemoveOnly => remove_only(&mut cli, &name, CAPTURE_SKIPPED_PROBE),
                CleanupPolicy::CaptureThenPark => unreachable!("a probe never parks"),
                CleanupPolicy::CaptureThenRemove => {
                    capture_then_remove(&mut cli, &name, &dir, None, &[])
                }
            };
            if report.removal.is_ok() {
                removed += 1;
            }
        }

        assert_eq!(
            removed, PROBES,
            "{removed} of {PROBES} probe containers were removed — dropping the capture must not \
             drop the removal with it"
        );
        let left = std::fs::read_dir(&root).expect("the tree").count();
        assert_eq!(
            left, 0,
            "{PROBES} probes left {left} directories behind; each probe mints a new job id, so any \
             per-probe directory grows without bound on the seller's own disk"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    // The state a fake that always succeeds cannot reach: docker no longer knows this container.
    //
    // ⚠ **This test exists because red-proving does not check fixture fidelity.** An assertion shown
    // to go red is proven LIVE; it is not proven to be asking about the real world. A capture suite
    // whose `inspect` always succeeds passes identically whether the container survives to be
    // inspected or is deleted the instant it exits — which is not hypothetical, it is precisely how
    // `--rm` stayed invisible through a full red-prove of this module.
    #[test]
    fn an_already_gone_container_is_never_reported_as_a_clean_capture() {
        let dir = capture_dir("gone");
        let mut cli = RecordingDocker::new(&dir);
        cli.container_absent = true;
        let report = capture_then_remove(&mut cli, "maxplayer-job-g1", &dir, None, &[]);

        match &report.capture {
            CaptureOutcome::Failed(_) => {}
            other => panic!(
                "a container docker cannot resolve must report a capture FAILURE, not {other:?}"
            ),
        }
        assert!(
            !dir.join("inspect.txt").exists() && !dir.join("logs.txt").exists(),
            "nothing may be written on behalf of a container that does not exist"
        );
        // Asserted rather than assumed, because the line after it depends on this: the fake models
        // `rm --force` against a vanished name as succeeding. If that model ever changes, THIS fires
        // and names the reason, instead of the next assertion failing without one.
        assert!(
            report.removal.is_ok(),
            "precondition — the modelled removal succeeds: {:?}",
            report.removal
        );
        assert!(
            report.evidence_lost(),
            "a gone container plus a failed capture is exactly the pair `evidence_lost` names, and \
             it must never be reachable without the report saying so"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // Nothing a capture writes may retain a credential. Three routes, three checks — because a
    // redactor that only knows patterns answers "clean" identically for text it simply does not
    // recognise.
    //
    // The structural half is the important one: `docker inspect` must never be asked for
    // `Config.Env`. On a run without credential containment that field holds the real
    // `ANTHROPIC_API_KEY` this module puts there with `-e`, so a bare inspect would persist a live
    // credential to a file. Absent by construction beats scrubbed afterwards.
    #[test]
    fn capture_retains_no_credential_header_or_token() {
        let format = inspect_argv("maxplayer-job-j3").join(" ");
        assert!(
            !format.contains("Config.Env") && !format.contains(".Env"),
            "a field-selected inspect must never request the container environment: {format}"
        );

        let secret = "sk-ant-api03-REALKEYMATERIALREALKEYMATERIAL";
        let text = format!(
            "starting up\nAuthorization: Bearer {secret}\nx-api-key: {secret}\nbody: {{\"key\":\"{secret}\"}}\nplain sk-short line"
        );
        let clean = redact(&text, &[secret.to_string()]);

        assert!(
            !clean.contains(secret),
            "the exact forwarded credential value must not survive redaction: {clean}"
        );
        assert!(
            !clean.contains("Bearer"),
            "a sensitive header's VALUE must go, not just the token inside it: {clean}"
        );
        assert!(
            clean.contains("starting up"),
            "redaction must leave the diagnostic text it exists to preserve: {clean}"
        );
        // A short `sk-` run in ordinary prose is not a token and must survive, or every capture file
        // becomes unreadable noise.
        assert!(
            clean.contains("sk-short"),
            "a short sk- run is prose, not a credential: {clean}"
        );
        // The pattern backstop, with NO value supplied — a credential the daemon never held.
        let unlisted = redact("token=sk-ant-api03-UNLISTEDBUTSTILLSECRET", &[]);
        assert!(
            !unlisted.contains("UNLISTEDBUTSTILLSECRET"),
            "a token shape must be caught even when its value was never forwarded: {unlisted}"
        );
    }

    // The job container and its netns holder are TWO per-job docker objects, and each must be
    // removable by its own exact name. One teardown story, two objects: the holder keeps the
    // namespace (its own `Drop` owns that, and this change does not touch it), and the job container
    // is this module's.
    //
    // ⚠ Bound, stated rather than implied: this asserts both removals are ISSUED against distinct
    // exact names. It does not observe docker, so it is not evidence that either container actually
    // disappeared — that needs a live run, which is gated until capture is active.
    #[test]
    fn job_and_holder_are_distinct_objects_removed_by_exact_name() {
        let job = job_container_name("j4");
        let holder = crate::sandbox_netns::holder_name("j4");
        assert_ne!(
            job, holder,
            "one name for both objects would make removing either ambiguous"
        );

        let remove_job = force_remove_argv(&job);
        assert_eq!(remove_job.last().map(String::as_str), Some(job.as_str()));
        assert!(
            remove_job.iter().any(|a| a == "--force"),
            "the container this exists for is still RUNNING — a plain rm would refuse: {remove_job:?}"
        );
        assert!(
            !remove_job.iter().any(|a| a == holder.as_str()),
            "removing the job container must not name the holder: {remove_job:?}"
        );
    }

    // `Drop` is the fallback for an unwind or an early return, and it is REMOVE-ONLY on purpose:
    // `NetnsHolder`'s own `Drop` states that failure there is logged and never propagated, so a
    // capture placed in a `Drop` is a guard whose failure mode is silence sitting over the evidence
    // itself. What `Drop` must do instead is say it skipped capture — otherwise "no diagnostics" is
    // ambiguous between *captured and found nothing* and *removed before anything captured it*.
    #[test]
    fn drop_fallback_is_remove_only_and_settling_disarms_it() {
        // Unsettled: an unwind or an early return reached the guard with no explicit cleanup. It must
        // SAY it skipped capture and then remove — never remove silently.
        assert_eq!(
            drop_fallback(false),
            DropFallback::ReportSkippedThenRemove,
            "an unsettled guard must report the skipped capture before removing, or 'no diagnostics' \
             is ambiguous between captured-and-found-nothing and removed-before-capture"
        );
        // Settled: the explicit evidence-first path ran, so the fallback must issue nothing rather
        // than report a skip that did not happen.
        assert_eq!(
            drop_fallback(true),
            DropFallback::Nothing,
            "a settled guard must not also run the fallback"
        );
        // The marker is an operator-facing interface — it is what gets grepped when a job has no
        // diagnostics — so its exact text is pinned.
        assert_eq!(CAPTURE_SKIPPED_MARKER, "capture_skipped=drop_fallback");

        let mut container = JobContainer::adopt(job_container_name("j5"));
        assert_eq!(container.name(), "maxplayer-job-j5");
        container.settle();
        drop(container);
    }

    // The evidence must not land where the job being diagnosed can rewrite it. The workdir is the ONE
    // host path bind-mounted into the container, so diagnostics go to a sibling directory instead —
    // and the inversion of `job_workdir` is checked rather than assumed, because a wrong directory
    // scatters diagnostics somewhere nobody looks, which reads exactly like a capture that never ran.
    #[test]
    fn diagnostics_land_outside_the_bind_mounted_workdir() {
        let home = Path::new("/home/seat/.maxplayer");
        let workdir = home.join("seller-jobs").join("job-7");
        let dir = job_diagnostics_dir(&workdir).expect("a job_workdir inverts");
        // The containment property FIRST, and on its own line, so it can fail by itself. Asserted
        // before the exact path because it is the load-bearing one: a capture written inside the
        // bind mount could be rewritten by the very job it indicts.
        assert!(
            !dir.starts_with(&workdir),
            "diagnostics inside the mount could be rewritten by the job they indict: {}",
            dir.display()
        );
        assert_eq!(dir, home.join("seller-diagnostics").join("job-7"));
        // Not a path `job_workdir` built ⇒ no guess.
        assert_eq!(job_diagnostics_dir(Path::new("/tmp/elsewhere/job-7")), None);
    }

    // The v1 posture runs the job under gVisor on Linux by naming a container runtime. Unset ⇒ the
    // argv carries no `--runtime` (the daemon default, `runc`); set ⇒ `docker run --runtime <name>`,
    // and it must precede the image or docker reads it as the agent command. A Mac seat is the unset
    // case — the platform VM is its boundary, so no runtime override is named.
    // A padded `runtime` is runsc for the §5.6 gate (which trims), so `--runtime` must be the
    // trimmed name too, or the gate would vouch for a runtime docker is never asked to run.
    #[test]
    fn a_padded_runtime_is_trimmed_once_for_the_gate_and_the_argv() {
        let config =
            crate::home::parse_config_toml("[sandbox]\nmode='docker'\nruntime=' runsc '\n")
                .unwrap();
        assert!(crate::session::seat_runs_runsc(config.sandbox.as_ref()));
        let policy = SandboxPolicy::from_config(config.sandbox.as_ref()).unwrap();
        let launch = policy
            .launch(&argv(&["claude-agent-acp"]), &job(Path::new("/w"), &[]))
            .expect("command");
        assert!(
            windowed(&launch.args, &["--runtime", "runsc"]),
            "{:?}",
            launch.args
        );
        assert!(
            !launch.args.iter().any(|a| a == " runsc "),
            "{:?}",
            launch.args
        );
    }

    #[test]
    fn docker_runtime_is_named_only_when_configured_and_precedes_the_image() {
        // Unset: no --runtime anywhere.
        let default_rt = SandboxPolicy::docker(DockerPolicy {
            image: "maxplayer-sandbox:latest".into(),
            forward_env: Vec::new(),
            runtime: None,
            network: None,
            proxy_ports: None,
            file_credentials: Vec::new(),
            mcp_tools: Vec::new(),
            dns_servers: Vec::new(),
            container_delivery: None,
        });
        let launch = default_rt
            .launch(&argv(&["claude-agent-acp"]), &job(Path::new("/w"), &[]))
            .expect("command");
        assert!(
            !launch.args.iter().any(|a| a == "--runtime"),
            "an unset runtime must not emit a --runtime flag: {:?}",
            launch.args
        );

        // Set: --runtime runsc, before the image.
        let gvisor = SandboxPolicy::docker(DockerPolicy {
            image: "maxplayer-sandbox:latest".into(),
            forward_env: Vec::new(),
            runtime: Some("runsc".into()),
            network: None,
            proxy_ports: None,
            file_credentials: Vec::new(),
            mcp_tools: Vec::new(),
            dns_servers: Vec::new(),
            container_delivery: None,
        });
        let launch = gvisor
            .launch(&argv(&["claude-agent-acp"]), &job(Path::new("/w"), &[]))
            .expect("command");
        assert!(
            windowed(&launch.args, &["--runtime", "runsc"]),
            "a configured runtime must reach the argv: {:?}",
            launch.args
        );
        let runtime_at =
            launch.args.iter().position(|a| a == "runsc").expect("runtime value in argv");
        let image_at = launch
            .args
            .iter()
            .position(|a| a == "maxplayer-sandbox:latest")
            .expect("the image is in the argv");
        assert!(
            runtime_at < image_at,
            "the runtime must precede the image, or docker reads it as the agent command: {:?}",
            launch.args
        );
    }

    // The #797 sandbox network reaches the argv when configured, and is absent when not. The
    // absent case is the one worth pinning: the flag must not appear at all, because an empty
    // `--network ` is a docker error and a defaulted one would silently move every existing seat
    // off the network its containers run on today.
    #[test]
    fn a_configured_sandbox_network_reaches_the_argv_and_an_unset_one_emits_no_flag() {
        let unset = SandboxPolicy::docker(DockerPolicy {
            image: "maxplayer-sandbox:latest".into(),
            forward_env: Vec::new(),
            runtime: None,
            network: None,
            proxy_ports: None,
            file_credentials: Vec::new(),
            mcp_tools: Vec::new(),
            dns_servers: Vec::new(),
            container_delivery: None,
        });
        let launch = unset
            .launch(&argv(&["claude-agent-acp"]), &job(Path::new("/w"), &[]))
            .expect("command");
        assert!(
            !launch.args.iter().any(|a| a == "--network"),
            "an unset network must not emit a --network flag: {:?}",
            launch.args
        );

        let joined = SandboxPolicy::docker(DockerPolicy {
            image: "maxplayer-sandbox:latest".into(),
            forward_env: Vec::new(),
            runtime: None,
            network: Some("maxplayer-sbx".into()),
            proxy_ports: None,
            file_credentials: Vec::new(),
            mcp_tools: Vec::new(),
            dns_servers: Vec::new(),
            container_delivery: None,
        });
        let launch = joined
            .launch(&argv(&["claude-agent-acp"]), &job(Path::new("/w"), &[]))
            .expect("command");
        assert!(
            windowed(&launch.args, &["--network", "maxplayer-sbx"]),
            "a configured network must reach the argv: {:?}",
            launch.args
        );
        // Same ordering hazard as `--runtime`: a run flag after the image is read as the agent
        // command, so the container would launch with `--network` as its argv0.
        let network_at =
            launch.args.iter().position(|a| a == "maxplayer-sbx").expect("network value in argv");
        let image_at = launch
            .args
            .iter()
            .position(|a| a == "maxplayer-sandbox:latest")
            .expect("the image is in the argv");
        assert!(
            network_at < image_at,
            "the network must precede the image, or docker reads it as the agent command: {:?}",
            launch.args
        );
    }

    // from_config threads the network and the proxy port range through, and refuses a malformed
    // range at config-resolution time rather than at job time.
    #[test]
    fn from_config_resolves_the_network_and_the_proxy_port_range() {
        use crate::home::{SandboxConfig, SandboxMode};
        let configured = SandboxConfig {
            mode: SandboxMode::Docker,
            image: Some("img".into()),
            network: Some("maxplayer-sbx".into()),
            proxy_port_range: Some("49200-49299".into()),
            ..Default::default()
        };
        let policy = SandboxPolicy::from_config(Some(&configured)).expect("ok");
        assert_eq!(policy.sandbox_network(), Some("maxplayer-sbx"));
        assert_eq!(
            policy.proxy_ports(),
            Some(crate::sandbox_net::PortRange::new(49200, 49299).unwrap())
        );

        // Unset ⇒ both absent. This is the shipped behaviour and it must survive the new fields.
        let bare =
            SandboxConfig { mode: SandboxMode::Docker, image: Some("img".into()), ..Default::default() };
        let policy = SandboxPolicy::from_config(Some(&bare)).expect("ok");
        assert_eq!(policy.sandbox_network(), None);
        assert_eq!(policy.proxy_ports(), None);

        // Blank strings are unset, not an empty flag and not a parse error.
        let blank = SandboxConfig {
            mode: SandboxMode::Docker,
            image: Some("img".into()),
            network: Some("   ".into()),
            proxy_port_range: Some("  ".into()),
            ..Default::default()
        };
        let policy = SandboxPolicy::from_config(Some(&blank)).expect("blank is unset, not invalid");
        assert_eq!(policy.sandbox_network(), None);
        assert_eq!(policy.proxy_ports(), None);

        // A malformed range FAILS resolution. The alternative — falling back to an ephemeral port —
        // would put the proxy outside the range the firewall pinhole names, so every job would fail
        // to reach its model with nothing naming the port as the cause.
        let bad = SandboxConfig {
            mode: SandboxMode::Docker,
            image: Some("img".into()),
            proxy_port_range: Some("49300-49200".into()),
            ..Default::default()
        };
        let error = SandboxPolicy::from_config(Some(&bad)).expect_err("an inverted range must fail");
        assert!(
            matches!(&error, ExecError::Config(message) if message.contains("proxy_port_range")),
            "the refusal must name the config key an operator has to fix: {error:?}"
        );
    }

    #[test]
    fn codex_chatgpt_auth_path_must_be_absolute() {
        let config = crate::home::SandboxConfig {
            mode: crate::home::SandboxMode::Docker,
            codex_chatgpt: Some(crate::home::CodexChatgptConfig {
                auth_file: PathBuf::from(".codex/auth.json"),
            }),
            ..Default::default()
        };

        let error = SandboxPolicy::from_config(Some(&config))
            .expect_err("a relative Codex auth path must fail at config resolution");
        assert!(
            error.to_string().contains("codex_chatgpt")
                && error.to_string().contains("must be absolute"),
            "the error must name the setting and the problem: {error}"
        );
    }

    #[cfg(feature = "acp")]
    #[test]
    fn codex_chatgpt_does_not_activate_for_a_claude_command() {
        let config = crate::home::SandboxConfig {
            mode: crate::home::SandboxMode::Docker,
            codex_chatgpt: Some(crate::home::CodexChatgptConfig {
                auth_file: PathBuf::from("/does/not/exist/auth.json"),
            }),
            ..Default::default()
        };
        let policy = SandboxPolicy::from_config(Some(&config)).expect("valid policy");

        let session = codex_chatgpt_session_for_command(
            &policy,
            &argv(&["claude-agent-acp"]),
            Duration::from_secs(60),
        )
        .expect("a non-Codex command must not read the absent auth file");
        assert!(session.is_none());
    }

    #[cfg(feature = "acp")]
    #[tokio::test]
    async fn codex_chatgpt_docker_containment_exposes_only_placeholders() {
        const ACCOUNT_ID: &str = "synthetic-chatgpt-account";
        const REFRESH_TOKEN: &str = "synthetic-refresh-token-must-stay-on-host";
        const OPENAI_KEY: &str = "sk-host-api-key-must-not-cross";
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::SystemTime::UNIX_EPOCH)
            .expect("time after epoch")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "maxplayer-codex-chatgpt-launch-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create auth directory");
        let auth_file = dir.join("auth.json");
        let access_token = crate::credential_proxy::mint_jwt_placeholder(
            "access",
            Duration::from_secs(2 * 60 * 60),
        );
        let auth = serde_json::json!({
            "tokens": {
                "access_token": access_token,
                "account_id": ACCOUNT_ID,
                "refresh_token": REFRESH_TOKEN,
            }
        });
        std::fs::write(
            &auth_file,
            serde_json::to_vec(&auth).expect("serialize auth"),
        )
        .expect("write auth");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&auth_file, std::fs::Permissions::from_mode(0o600))
                .expect("set auth permissions");
        }
        let config = crate::home::SandboxConfig {
            mode: crate::home::SandboxMode::Docker,
            image: Some("maxplayer-sandbox:test".into()),
            codex_chatgpt: Some(crate::home::CodexChatgptConfig {
                auth_file: auth_file.clone(),
            }),
            harnesses: crate::home::HarnessSessionSettings {
                codex: Some(crate::home::CodexSessionSettings {
                    model: "gpt-5.6-sol".into(),
                    reasoning_effort: crate::home::CodexReasoningEffort::High,
                }),
            },
            ..Default::default()
        };
        let policy = SandboxPolicy::from_config(Some(&config)).expect("valid policy");
        let command = argv(&["/usr/local/bin/codex-acp"]);
        let job_lifetime = Duration::from_secs(60);
        let session = codex_chatgpt_session_for_command(&policy, &command, job_lifetime)
            .expect("read the synthetic session");
        assert!(
            session.is_some(),
            "a codex-acp basename must activate the mode"
        );

        let forwarded = vec![
            ("OPENAI_API_KEY".to_owned(), OPENAI_KEY.to_owned()),
            (
                "OPENAI_BASE_URL".to_owned(),
                "https://api.openai.com".to_owned(),
            ),
            (
                "CODEX_ACCESS_TOKEN".to_owned(),
                "ambient-codex-token".to_owned(),
            ),
            ("CODEX_CONFIG".to_owned(), "ambient-codex-config".to_owned()),
            ("MODEL_PROVIDER".to_owned(), "ambient-provider".to_owned()),
            (
                "DEFAULT_AUTH_REQUEST".to_owned(),
                "ambient-default-auth-request".to_owned(),
            ),
            (
                "MY_COPIED_SESSION".to_owned(),
                format!("prefix {access_token} account {ACCOUNT_ID}"),
            ),
        ];
        let containment = start_credential_containment(
            &forwarded,
            policy.file_credentials(),
            &[],
            session,
            job_lifetime,
            None,
            crate::credential_proxy::PROXY_HOST_ALIAS,
        )
        .await
        .expect("start the local proxy")
        .expect("the Codex session needs containment");

        for (_, value) in &containment.env {
            for real in [
                access_token.as_str(),
                ACCOUNT_ID,
                REFRESH_TOKEN,
                OPENAI_KEY,
                "ambient-codex-token",
                "ambient-codex-config",
                "ambient-provider",
                "ambient-default-auth-request",
            ] {
                assert!(
                    !value.contains(real),
                    "a host value reached the container environment"
                );
            }
        }
        for name in [
            "OPENAI_API_KEY",
            "OPENAI_BASE_URL",
            "CODEX_ACCESS_TOKEN",
            "CODEX_CONFIG",
            "MODEL_PROVIDER",
        ] {
            assert!(
                !containment.env.iter().any(|(key, _)| key == name),
                "the subscription mode must remove {name}"
            );
        }
        let auth_request_json = containment
            .env
            .iter()
            .find(|(key, _)| key == "DEFAULT_AUTH_REQUEST")
            .map(|(_, value)| value)
            .expect("the container receives the default gateway auth request");
        let auth_request: serde_json::Value =
            serde_json::from_str(auth_request_json).expect("valid JSON");
        assert_eq!(auth_request["methodId"], "gateway");
        let gateway = &auth_request["_meta"]["gateway"];
        assert_eq!(gateway["providerName"], "Maxplayer ChatGPT");
        assert!(
            gateway["baseUrl"]
                .as_str()
                .expect("proxy base URL")
                .starts_with("http://host.docker.internal:"),
            "the adapter gateway must point at the per-job proxy"
        );
        let headers = &gateway["headers"];
        let authorization = headers["Authorization"]
            .as_str()
            .expect("placeholder authorization header");
        let access_placeholder = authorization
            .strip_prefix("Bearer ")
            .expect("bearer placeholder");
        let account_placeholder = headers["ChatGPT-Account-ID"]
            .as_str()
            .expect("account placeholder");
        assert_ne!(access_placeholder, access_token);
        assert_ne!(account_placeholder, ACCOUNT_ID);

        let request_headers = vec![
            ("Authorization".to_owned(), authorization.to_owned()),
            (
                "ChatGPT-Account-ID".to_owned(),
                account_placeholder.to_owned(),
            ),
        ];
        match containment
            .proxy
            .engine()
            .authorize_request("POST", "/responses", &request_headers, None)
        {
            crate::credential_proxy::Decision::Forward { headers, .. } => {
                assert!(headers.iter().any(|(name, value)| {
                    name.eq_ignore_ascii_case("authorization")
                        && value == &format!("Bearer {access_token}")
                }));
                assert!(headers.iter().any(|(name, value)| {
                    name.eq_ignore_ascii_case("chatgpt-account-id") && value == ACCOUNT_ID
                }));
            }
            other => panic!("the typed session was not registered: {other:?}"),
        }

        let launch = policy
            .launch(
                &command,
                &job(Path::new("/tmp/maxplayer-job"), &containment.env),
            )
            .expect("build Docker argv");
        let container_view = std::iter::once(&launch.program)
            .chain(launch.args.iter())
            .cloned()
            .collect::<Vec<_>>()
            .join("\n");
        for real in [access_token.as_str(), ACCOUNT_ID, REFRESH_TOKEN, OPENAI_KEY] {
            assert!(
                !container_view.contains(real),
                "a real value reached Docker argv"
            );
        }

        drop(containment);
        let _ = std::fs::remove_dir_all(dir);
    }

    // The container-delivery switch (Track B). ON by default under `docker` — a docker seat that
    // never names the key delivers from inside its container — and the two companion keys take
    // their documented defaults.
    //
    // ⛔ THE DEFAULT MOVES ONLY WHERE A CONTAINER EXISTS. `SandboxMode::Launcher` is the `#[default]`
    // mode, so a blanket "on" would turn every seat that never opted into docker into a seat that
    // refuses to boot. That is why the field is `Option<bool>`: the absent key means ON under docker
    // and means nothing at all under launcher.
    #[test]
    fn container_delivery_defaults_on_under_docker_and_never_under_launcher() {
        use crate::home::{ContainerDeliveryToken, SandboxConfig, SandboxMode};

        let fresh_default = Some(ContainerDeliveryPolicy {
            token: ContainerDeliveryToken::FreshAfterAgent,
            token_cap_secs: DEFAULT_CONTAINER_DELIVERY_TOKEN_CAP_SECS,
        });

        // ROW 1 — docker, key ABSENT ⇒ the container path. This is the new default, and it is the
        // row that every existing docker seat lands on when it upgrades.
        let defaulted = SandboxConfig { mode: SandboxMode::Docker, ..Default::default() };
        assert_eq!(defaulted.container_delivery, None, "the fixture must not name the key");
        let policy = SandboxPolicy::from_config_as(Some(&defaulted), NON_ROOT_UID).expect("docker policy");
        assert_eq!(
            policy.container_delivery(),
            fresh_default,
            "a docker seat that never named the key delivers from the container"
        );
        assert!(defaulted.container_delivery_enabled(NON_ROOT_UID), "and the config helper agrees");

        // ROW 2 — docker, `true` ⇒ the container path, said out loud. Same verdict as row 1.
        let on = SandboxConfig {
            mode: SandboxMode::Docker,
            container_delivery: Some(true),
            ..Default::default()
        };
        let policy = SandboxPolicy::from_config_as(Some(&on), NON_ROOT_UID).expect("docker policy");
        assert_eq!(
            policy.container_delivery(),
            fresh_default,
            "on ⇒ fresh-after-agent tokens and the 6 h cap"
        );
        assert!(on.container_delivery_enabled(NON_ROOT_UID));
        assert_eq!(DEFAULT_CONTAINER_DELIVERY_TOKEN_CAP_SECS, 6 * 60 * 60);

        // ROW 3 — docker, `false` ⇒ the HOST path. The explicit opt-out, which must keep working:
        // it is the only way a docker seat stays on the path it had before the default moved.
        let opted_out = SandboxConfig {
            mode: SandboxMode::Docker,
            container_delivery: Some(false),
            ..Default::default()
        };
        let policy = SandboxPolicy::from_config_as(Some(&opted_out), NON_ROOT_UID).expect("docker policy");
        assert_eq!(
            policy.container_delivery(),
            None,
            "container_delivery = false keeps the host delivery path"
        );
        assert!(!opted_out.container_delivery_enabled(NON_ROOT_UID));

        // ROW 4 — launcher, key ABSENT ⇒ the host path, and NO refusal. The most important row of
        // the seven: this is every seat that never opted into docker.
        let launcher = SandboxConfig { mode: SandboxMode::Launcher, ..Default::default() };
        let policy = SandboxPolicy::from_config_as(Some(&launcher), NON_ROOT_UID)
            .expect("an absent key under launcher must never refuse");
        assert_eq!(policy.container_delivery(), None);
        assert!(!launcher.container_delivery_enabled(NON_ROOT_UID), "launcher mode has no container");

        // ROW 6 — launcher, `false` ⇒ the host path, and no refusal: it names the path launcher
        // mode already takes, so it contradicts nothing.
        let launcher_off = SandboxConfig {
            mode: SandboxMode::Launcher,
            container_delivery: Some(false),
            ..Default::default()
        };
        let policy = SandboxPolicy::from_config_as(Some(&launcher_off), NON_ROOT_UID)
            .expect("container_delivery = false under launcher must never refuse");
        assert_eq!(policy.container_delivery(), None);
        assert!(!launcher_off.container_delivery_enabled(NON_ROOT_UID));

        // The companion keys resolve on top of the default, with no switch named at all.
        let long_lived = SandboxConfig {
            mode: SandboxMode::Docker,
            container_delivery_token: Some(ContainerDeliveryToken::LongLived),
            container_delivery_token_cap_secs: Some(3_600),
            ..Default::default()
        };
        let policy = SandboxPolicy::from_config_as(Some(&long_lived), NON_ROOT_UID).expect("docker policy");
        assert_eq!(
            policy.container_delivery(),
            Some(ContainerDeliveryPolicy {
                token: ContainerDeliveryToken::LongLived,
                token_cap_secs: 3_600,
            })
        );

        // ...and they are INERT under the explicit opt-out, rather than an error: an operator may
        // stage the token mode before dropping `container_delivery = false`.
        let staged = SandboxConfig {
            mode: SandboxMode::Docker,
            container_delivery: Some(false),
            container_delivery_token: Some(ContainerDeliveryToken::LongLived),
            ..Default::default()
        };
        let policy = SandboxPolicy::from_config_as(Some(&staged), NON_ROOT_UID).expect("docker policy");
        assert_eq!(policy.container_delivery(), None);

        // A pass-through policy — no `[sandbox]` section at all — has no container to deliver from.
        assert_eq!(SandboxPolicy::passthrough().container_delivery(), None);
        assert_eq!(
            SandboxPolicy::from_config_as(None, NON_ROOT_UID).expect("no section").container_delivery(),
            None,
            "a seat with no [sandbox] section keeps the host path"
        );

        // ROWS 8-10 — the container would run as ROOT (uid 0: a seat whose daemon runs as root).
        // The job is then root inside the container, where the same-uid boundary between it and the
        // delivery orchestrator is weakest, so the absent key resolves to the HOST path there; the
        // container path takes an explicit opt-in; the opt-out is unchanged. RED ON REVERT: the
        // absent key resolved to the container under every uid.
        let policy =
            SandboxPolicy::from_config_as(Some(&defaulted), ROOT_UID).expect("docker policy");
        assert_eq!(
            policy.container_delivery(),
            None,
            "root + absent ⇒ the host path, not the docker default"
        );
        assert!(!defaulted.container_delivery_enabled(ROOT_UID));
        let policy = SandboxPolicy::from_config_as(Some(&on), ROOT_UID).expect("docker policy");
        assert_eq!(
            policy.container_delivery(),
            fresh_default,
            "root + true ⇒ the operator chose the container"
        );
        assert!(on.container_delivery_enabled(ROOT_UID));
        let policy =
            SandboxPolicy::from_config_as(Some(&opted_out), ROOT_UID).expect("docker policy");
        assert_eq!(policy.container_delivery(), None);
        assert!(!opted_out.container_delivery_enabled(ROOT_UID));

        // `from_config` resolves for the uid this daemon's container gets — the same read that
        // `docker run --user` is built from — so a booting seat and this table agree.
        let for_this_daemon = SandboxPolicy::from_config_as(Some(&defaulted), job_identity().0)
            .expect("docker policy");
        assert_eq!(
            SandboxPolicy::from_config(Some(&defaulted)).expect("docker policy"),
            for_this_daemon
        );
    }

    // ROWS 5 and 7 — refused under `launcher` mode, each key on its own, because launcher mode
    // creates no container to move the git steps into. `container_delivery = true` is a config that
    // says two different things about where git runs; the two token keys describe a token only a
    // container ever asks for.
    #[test]
    fn container_delivery_keys_are_refused_outside_docker_mode() {
        use crate::home::{ContainerDeliveryToken, SandboxConfig, SandboxMode};
        let cases = [
            SandboxConfig {
                mode: SandboxMode::Launcher,
                container_delivery: Some(true),
                ..Default::default()
            },
            SandboxConfig {
                mode: SandboxMode::Launcher,
                container_delivery_token: Some(ContainerDeliveryToken::FreshAfterAgent),
                ..Default::default()
            },
            SandboxConfig {
                mode: SandboxMode::Launcher,
                container_delivery_token_cap_secs: Some(60),
                ..Default::default()
            },
            // A token key still refuses even next to the accepted `container_delivery = false`:
            // the value that is accepted is the switch, never the token keys.
            SandboxConfig {
                mode: SandboxMode::Launcher,
                container_delivery: Some(false),
                container_delivery_token: Some(ContainerDeliveryToken::LongLived),
                ..Default::default()
            },
        ];
        for config in cases {
            let error = SandboxPolicy::from_config(Some(&config))
                .expect_err("a container-delivery key under launcher mode must be refused");
            let message = error.to_string();
            assert!(
                message.contains("container_delivery") && message.contains("mode = \"docker\""),
                "the refusal names the keys and the mode they need: {message}"
            );
        }
        // Control: launcher mode with none of the keys resolves as before.
        SandboxPolicy::from_config(Some(&SandboxConfig {
            mode: SandboxMode::Launcher,
            launcher: vec!["env".to_owned()],
            ..Default::default()
        }))
        .expect("launcher mode without the keys is unchanged");
    }

    // A zero cap is a typo that would refuse every long-lived mint; it is refused at config time.
    #[test]
    fn container_delivery_zero_cap_is_refused() {
        use crate::home::{SandboxConfig, SandboxMode};
        let error = SandboxPolicy::from_config(Some(&SandboxConfig {
            mode: SandboxMode::Docker,
            container_delivery: Some(true),
            container_delivery_token_cap_secs: Some(0),
            ..Default::default()
        }))
        .expect_err("a zero cap is refused");
        assert!(error.to_string().contains("container_delivery_token_cap_secs"), "{error}");
    }

    // The keys parse from the TOML an operator writes, in the documented spelling, and a config
    // that never names the switch serialises WITHOUT it.
    //
    // ⛔ THE WRITE-BACK IS WHAT MAKES THE DEFAULT REACHABLE. `maxplayer` rewrites `config.toml`
    // whenever it saves; if an absent switch were written back as `container_delivery = false`, the
    // first save after the upgrade would pin every docker seat to the host path for ever, and the
    // new default would reach nobody. `skip_serializing_if = "Option::is_none"` is that guarantee,
    // and this is the test that holds it.
    #[test]
    fn container_delivery_keys_parse_from_toml_and_an_unset_switch_stays_unset() {
        use crate::home::{ContainerDeliveryToken, SandboxConfig, SandboxMode};
        let parsed: SandboxConfig = toml::from_str(
            "mode = \"docker\"\n\
             container_delivery = true\n\
             container_delivery_token = \"long-lived\"\n\
             container_delivery_token_cap_secs = 7200\n",
        )
        .expect("the documented spelling parses");
        assert_eq!(parsed.container_delivery, Some(true));
        assert_eq!(parsed.container_delivery_token, Some(ContainerDeliveryToken::LongLived));
        assert_eq!(parsed.container_delivery_token_cap_secs, Some(7_200));
        // The opt-out parses as `Some(false)`, never as "absent": the difference between the two is
        // the difference between the host path and the new default.
        let opted_out: SandboxConfig =
            toml::from_str("mode = \"docker\"\ncontainer_delivery = false\n").expect("parses");
        assert_eq!(opted_out.container_delivery, Some(false));
        assert!(!opted_out.container_delivery_enabled(NON_ROOT_UID));
        // ...and a config that names no switch parses as absent, which resolves to ON under docker.
        let silent: SandboxConfig = toml::from_str("mode = \"docker\"\n").expect("parses");
        assert_eq!(silent.container_delivery, None);
        assert!(silent.container_delivery_enabled(NON_ROOT_UID));

        let fresh: SandboxConfig =
            toml::from_str("mode = \"docker\"\ncontainer_delivery_token = \"fresh-after-agent\"\n")
                .expect("parses");
        assert_eq!(fresh.container_delivery_token, Some(ContainerDeliveryToken::FreshAfterAgent));
        assert!(
            toml::from_str::<SandboxConfig>("mode = \"docker\"\ncontainer_delivery_token = \"forever\"\n")
                .is_err(),
            "an unknown token mode is refused, never defaulted"
        );

        // A config that never set the switch does not GAIN it on write-back.
        let unset = SandboxConfig { mode: SandboxMode::Docker, ..Default::default() };
        let written = toml::to_string(&unset).expect("serialises");
        assert!(
            !written.contains("container_delivery"),
            "an unset switch leaves no trace in the written config: {written}"
        );
        // Round-trip: the written config still resolves to the default, so a save cannot silently
        // move a seat off the container path.
        let reread: SandboxConfig = toml::from_str(&written).expect("re-parses");
        assert_eq!(reread, unset);
        assert!(reread.container_delivery_enabled(NON_ROOT_UID));

        // The explicit opt-out, by contrast, MUST survive a write-back: an operator who chose the
        // host path keeps it across every save.
        let kept = SandboxConfig {
            mode: SandboxMode::Docker,
            container_delivery: Some(false),
            ..Default::default()
        };
        let written = toml::to_string(&kept).expect("serialises");
        assert!(
            written.contains("container_delivery = false"),
            "the opt-out must be written back verbatim: {written}"
        );
        let reread: SandboxConfig = toml::from_str(&written).expect("re-parses");
        assert_eq!(reread, kept);
        assert!(!reread.container_delivery_enabled(NON_ROOT_UID));
    }

    // from_config threads the runtime through, and a blank string is treated as unset rather than
    // forwarded as an empty `--runtime ` that docker would reject.
    #[test]
    fn from_config_resolves_and_trims_the_runtime() {
        use crate::home::{SandboxConfig, SandboxMode};
        let with_runtime = SandboxConfig {
            mode: SandboxMode::Docker,
            image: Some("img".into()),
            runtime: Some("runsc".into()),
            ..Default::default()
        };
        let policy = SandboxPolicy::from_config(Some(&with_runtime)).expect("ok");
        let launch = policy
            .launch(&argv(&["claude-agent-acp"]), &job(Path::new("/w"), &[]))
            .expect("command");
        assert!(windowed(&launch.args, &["--runtime", "runsc"]), "{:?}", launch.args);

        // A blank runtime is a config no-op, not an empty flag.
        let blank = SandboxConfig { runtime: Some("  ".into()), ..with_runtime };
        let policy = SandboxPolicy::from_config(Some(&blank)).expect("ok");
        let launch = policy
            .launch(&argv(&["claude-agent-acp"]), &job(Path::new("/w"), &[]))
            .expect("command");
        assert!(
            !launch.args.iter().any(|a| a == "--runtime"),
            "a blank runtime must not emit a --runtime flag: {:?}",
            launch.args
        );
    }

    // A container inherits NOTHING from the daemon, so an agent CLI inside it has no credential
    // unless one is carried in. This is the allowlist that carries it — and the reason it is an
    // allowlist rather than "forward the environment" is that the container runs a stranger's code:
    // every variable that crosses is one the job can read. The whole-environment case below is the
    // one that must never regress.
    #[test]
    fn only_allowlisted_agent_auth_env_crosses_into_the_container() {
        let daemon_env = |key: &str| -> Option<String> {
            match key {
                "ANTHROPIC_API_KEY" => Some("sk-ant-xxx".to_owned()),
                "OPENAI_API_KEY" => Some("sk-oai-xxx".to_owned()),
                // Set in the daemon, NOT on the allowlist, and must not cross.
                "AWS_SECRET_ACCESS_KEY" => Some("the-seat's-other-secret".to_owned()),
                "MAXPLAYER_HOME" => Some("/home/seller/.maxplayer".to_owned()),
                _ => None,
            }
        };
        let docker = SandboxPolicy::docker(DockerPolicy {
            image: "maxplayer-sandbox:latest".into(),
            forward_env: Vec::new(),
            runtime: None,
            network: None,
            proxy_ports: None,
            file_credentials: Vec::new(),
            mcp_tools: Vec::new(),
            dns_servers: Vec::new(),
            container_delivery: None,
        });
        let carried = forwarded_agent_env_from(&docker, daemon_env);
        let names: Vec<&str> = carried.iter().map(|(k, _)| k.as_str()).collect();

        assert!(names.contains(&"ANTHROPIC_API_KEY") && names.contains(&"OPENAI_API_KEY"));
        assert!(
            !names.contains(&"AWS_SECRET_ACCESS_KEY"),
            "an unrelated daemon secret must never reach a stranger's job: {names:?}"
        );
        assert!(
            !names.contains(&"MAXPLAYER_HOME"),
            "the seat's own paths are not the agent's business: {names:?}"
        );
        // An allowlisted name that is UNSET must not become `-e FOO=`, which would blank out a value
        // an operator baked into their image.
        assert!(
            !names.contains(&"ANTHROPIC_AUTH_TOKEN"),
            "an unset variable must not be forwarded empty: {carried:?}"
        );
    }

    fn file_cred() -> crate::home::FileCredential {
        crate::home::FileCredential {
            path: PathBuf::from("/home/seller/.config/cursor/auth.json"),
            field: "accessToken".into(),
            env: "CURSOR_AUTH_TOKEN".into(),
            upstream: "https://api2.cursor.sh".into(),
            endpoint_args: vec!["--endpoint".into()],
            legs: Vec::new(),
        }
    }

    fn docker_with(file_credentials: Vec<crate::home::FileCredential>) -> crate::home::SandboxConfig {
        crate::home::SandboxConfig {
            mode: crate::home::SandboxMode::Docker,
            file_credentials,
            ..Default::default()
        }
    }

    // A relative path is REFUSED at config resolution, not resolved against whatever cwd the daemon
    // happens to have. A daemon started by systemd need not share the operator's `$HOME`, so silently
    // resolving one would present as an auth failure inside the job with nothing naming the path.
    #[test]
    fn a_file_credential_path_must_be_absolute() {
        let relative = crate::home::FileCredential {
            path: PathBuf::from(".config/cursor/auth.json"),
            ..file_cred()
        };
        let error = SandboxPolicy::from_config(Some(&docker_with(vec![relative])))
            .expect_err("a relative path must be refused");
        let message = error.to_string();
        assert!(
            message.contains("must be absolute") && message.contains(".config/cursor/auth.json"),
            "the error must name the offending path: {message}"
        );
        SandboxPolicy::from_config(Some(&docker_with(vec![file_cred()])))
            .expect("an absolute path resolves");
    }

    // Every field is load-bearing, so a blank one is a config error rather than a silent no-op: a
    // blank endpoint flag would leave the client talking to the vendor, and a blank `env` would put
    // the placeholder nowhere — both presenting as an unexplained auth failure per job.
    #[test]
    fn a_file_credential_refuses_blank_fields_and_a_malformed_upstream() {
        for (label, cred) in [
            ("field", crate::home::FileCredential { field: "  ".into(), ..file_cred() }),
            ("env", crate::home::FileCredential { env: String::new(), ..file_cred() }),
            ("upstream", crate::home::FileCredential { upstream: " ".into(), ..file_cred() }),
            (
                "endpoint_args",
                crate::home::FileCredential { endpoint_args: vec!["".into()], ..file_cred() },
            ),
            (
                "endpoint_args",
                crate::home::FileCredential { endpoint_args: Vec::new(), ..file_cred() },
            ),
        ] {
            let error = SandboxPolicy::from_config(Some(&docker_with(vec![cred])))
                .expect_err("a blank {label} must be refused");
            assert!(
                error.to_string().contains(label),
                "the error must name which field was blank, got: {error}"
            );
        }
        let bad_upstream = crate::home::FileCredential {
            upstream: "api2.cursor.sh".into(), // no scheme
            ..file_cred()
        };
        let error = SandboxPolicy::from_config(Some(&docker_with(vec![bad_upstream])))
            .expect_err("an upstream with no scheme must be refused");
        assert!(error.to_string().contains("not a valid URL"), "{error}");
    }

    // The value is read from the file at call time. The failure messages are asserted to name the
    // FIELD and never a value: this file holds a live credential, so an error that quoted its content
    // would write the secret into a log the operator never chose to expose.
    #[cfg(feature = "acp")]
    #[test]
    fn read_file_credential_takes_the_named_field_and_no_error_quotes_a_value() {
        let dir = std::env::temp_dir().join(format!("mp852-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("auth.json");

        std::fs::write(
            &path,
            br#"{"accessToken":"the-real-one","refreshToken":"the-refresh-one"}"#,
        )
        .expect("write");
        let cred = crate::home::FileCredential { path: path.clone(), ..file_cred() };
        assert_eq!(read_file_credential(&cred).expect("reads"), "the-real-one");

        // The neighbouring refresh token is never read, which is what bounds a leaked placeholder to
        // one job: only the named field is ever substituted.
        let refresh_only =
            crate::home::FileCredential { field: "nonexistent".into(), ..cred.clone() };
        let error = read_file_credential(&refresh_only).expect_err("missing field");
        let message = error.to_string();
        assert!(message.contains("nonexistent"), "must name the field: {message}");
        assert!(
            !message.contains("the-real-one") && !message.contains("the-refresh-one"),
            "an error must never quote a credential value: {message}"
        );

        std::fs::write(&path, b"{not json").expect("write");
        let error = read_file_credential(&cred).expect_err("malformed json");
        let message = error.to_string();
        assert!(message.contains("not valid JSON"), "{message}");
        assert!(
            !message.contains("not json"),
            "a parse error must report position only, never content: {message}"
        );
        let _ = std::fs::remove_file(&path);
    }

    // RED-PROVE. The container sees a PLACEHOLDER and the redirect flag; the real credential appears
    // in neither, including inside an unrelated forwarded variable that happens to carry the same
    // secret. Pure transforms, so this needs no container, network, proxy or real key.
    #[cfg(feature = "acp")]
    #[test]
    fn a_file_credential_gives_the_container_a_placeholder_and_redirects_by_argv() {
        const REAL: &str = "REAL-CURSOR-SESSION-SENTINEL";
        let base_url = "http://host.docker.internal:41111";
        let cred = file_cred();
        let placeholder = crate::credential_proxy::mint_jwt_placeholder(
            "session",
            std::time::Duration::from_secs(600),
        );

        // The same value-based scrub the env-sourced entries get: a file-sourced secret that also
        // appears in a forwarded variable is replaced there too.
        let forwarded = vec![("SOME_OPERATOR_VAR".to_owned(), format!("prefix {REAL} suffix"))];
        let substitutions = vec![(REAL.to_owned(), placeholder.clone())];
        let mut view = contain_env_values(&forwarded, &substitutions, &[], base_url);
        let (file_env, argv_extra) =
            file_credential_launch_additions(&[(&cred, placeholder.clone())], base_url, |_| None)
                .expect("a credential without legs never consults the leg lookup");
        view.extend(file_env);

        assert!(
            view.iter().all(|(_, value)| !value.contains(REAL)),
            "the real credential reached the container view: {view:?}"
        );
        assert!(
            view.contains(&("CURSOR_AUTH_TOKEN".to_owned(), placeholder.clone())),
            "the placeholder must arrive in the variable the operator named: {view:?}"
        );
        assert_eq!(
            argv_extra,
            vec!["--endpoint".to_owned(), base_url.to_owned()],
            "the client is redirected by ITS OWN flag, because its base-URL env vars are ignored for \
             credential traffic"
        );
        // The client PARSES this value, so a placeholder that is not a well-formed JWT would be
        // refused locally and never reach the wire — presenting as "containment broke the seat".
        assert_eq!(placeholder.split('.').count(), 3, "placeholder must be a JWT: {placeholder}");
        assert!(
            !placeholder.contains('=') && !placeholder.contains('+') && !placeholder.contains('/'),
            "segments must be unpadded base64url: {placeholder}"
        );
    }

    // Containment now has TWO registries, and the auditor must enumerate both. A predicate over only
    // the built-in table would report a file-sourced credential as crossing UNCONTAINED — and, worse,
    // would let the doctor emit a completeness claim covering a registry it cannot see.
    //
    // Constructed directly rather than through `from_config`, which refuses this combination outright
    // (see below): the point here is the PREDICATE, so it is exercised where config validation cannot
    // mask it.
    #[test]
    fn the_uncontained_audit_counts_both_registries_not_just_the_table() {
        let cred = file_cred();
        let policy = SandboxPolicy::docker(DockerPolicy {
            image: "maxplayer-sandbox:latest".into(),
            forward_env: vec!["CURSOR_AUTH_TOKEN".into(), "MY_AGENT_TOKEN".into()],
            runtime: None,
            network: None,
            proxy_ports: None,
            file_credentials: vec![cred],
            mcp_tools: Vec::new(),
            dns_servers: Vec::new(),
            container_delivery: None,
        });
        let uncontained =
            uncontained_forwarded_credentials(&policy, |_| Some("set-to-something".to_owned()));
        assert!(
            !uncontained.contains(&"CURSOR_AUTH_TOKEN".to_owned()),
            "a file-sourced credential IS contained and must not be reported as leaking: \
             {uncontained:?}"
        );
        assert!(
            uncontained.contains(&"MY_AGENT_TOKEN".to_owned()),
            "an unrecognized forwarded variable must still be flagged, or this check has stopped \
             discriminating: {uncontained:?}"
        );
    }

    // Each leg's flags are emitted pointing at THAT leg's listener URL, never the primary's — the
    // addressing IS the routing, so getting this pairing wrong recreates the exact wrong-host
    // failure legs exist to fix.
    #[cfg(feature = "acp")]
    #[test]
    fn a_credential_leg_redirects_by_its_own_flags_to_its_own_listener() {
        let base_url = "http://host.docker.internal:41111";
        let leg_url = "http://host.docker.internal:41112";
        let mut cred = file_cred();
        cred.legs = vec![crate::home::CredentialLeg {
            endpoint_args: vec!["--agent-endpoint".into()],
            upstream: "https://agentn.global.api5.cursor.sh".into(),
        }];
        let (_, argv_extra) = file_credential_launch_additions(
            &[(&cred, "PLACEHOLDER".to_owned())],
            base_url,
            |upstream| {
                assert_eq!(upstream, "https://agentn.global.api5.cursor.sh");
                Some(leg_url.to_owned())
            },
        )
        .expect("a known leg must resolve");
        assert_eq!(
            argv_extra,
            vec![
                "--endpoint".to_owned(),
                base_url.to_owned(),
                "--agent-endpoint".to_owned(),
                leg_url.to_owned(),
            ],
            "the leg's flag must carry the leg's URL, the primary's flag the primary's"
        );
    }

    // A leg whose listener is missing is refused loudly, never silently pointed at the primary.
    #[cfg(feature = "acp")]
    #[test]
    fn a_leg_without_a_listener_is_refused_not_defaulted() {
        let mut cred = file_cred();
        cred.legs = vec![crate::home::CredentialLeg {
            endpoint_args: vec!["--agent-endpoint".into()],
            upstream: "https://agentn.global.api5.cursor.sh".into(),
        }];
        let refused = file_credential_launch_additions(
            &[(&cred, "PLACEHOLDER".to_owned())],
            "http://host.docker.internal:41111",
            |_| None,
        );
        assert!(refused.is_err(), "a missing leg listener must refuse the launch");
    }

    // Forwarding the same variable the placeholder occupies is refused, not merged. Both would arrive
    // as `-e NAME=…` and only one can win, so behaviour would rest on argument order; and a daemon
    // copy that DIFFERS from the file's (a stale export beside a re-logged-in file) is not in the
    // substitution set and would cross RAW.
    #[test]
    fn a_file_credential_variable_may_not_also_be_forwarded() {
        let mut config = docker_with(vec![file_cred()]);
        config.forward_env = vec!["CURSOR_AUTH_TOKEN".into()];
        let error = SandboxPolicy::from_config(Some(&config))
            .expect_err("the same variable from two sources must be refused");
        let message = error.to_string();
        assert!(
            message.contains("CURSOR_AUTH_TOKEN") && message.contains("also forwarded"),
            "the error must name the collision: {message}"
        );

        // A built-in allowlist name collides too — the allowlist forwards it without the operator
        // naming it, so the collision is invisible from `forward_env` alone.
        let mut builtin = docker_with(vec![crate::home::FileCredential {
            env: "ANTHROPIC_API_KEY".into(),
            ..file_cred()
        }]);
        builtin.forward_env = Vec::new();
        SandboxPolicy::from_config(Some(&builtin))
            .expect_err("a built-in allowlist name must collide too");

        // And the non-colliding case still resolves, so the guard is not refusing everything.
        SandboxPolicy::from_config(Some(&docker_with(vec![file_cred()])))
            .expect("a file credential with its own variable resolves");
    }

    // Two entries claiming one variable, refused at boot. Neither value is real, so this is
    // fail-visible rather than a leak — but the visible failure is a per-job auth rejection whose
    // cause is a config typo, and boot is where the operator is still looking at the config.
    #[test]
    fn two_file_credentials_may_not_claim_the_same_variable() {
        let doubled = docker_with(vec![
            file_cred(),
            crate::home::FileCredential { upstream: "https://other.example".into(), ..file_cred() },
        ]);
        let error = SandboxPolicy::from_config(Some(&doubled))
            .expect_err("one variable claimed twice must be refused");
        let message = error.to_string();
        assert!(
            message.contains("CURSOR_AUTH_TOKEN") && message.contains("two entries"),
            "the error must name the variable and the cause: {message}"
        );

        // Distinct variables still resolve, so the guard counts NAMES and not entries.
        SandboxPolicy::from_config(Some(&docker_with(vec![
            file_cred(),
            crate::home::FileCredential {
                env: "OTHER_TOKEN".into(),
                upstream: "https://other.example".into(),
                ..file_cred()
            },
        ])))
        .expect("two file credentials with distinct variables resolve");
    }

    // The launch-time half, for the sources config resolution cannot see: the delivery identity and
    // any base-URL override are assembled per job. Docker keeps the last `-e NAME=…`, so a
    // placeholder sharing a name with one of them is dropped and the vendor looks unreachable.
    #[test]
    fn a_docker_launch_refuses_a_placeholder_name_the_job_env_already_sets() {
        let policy =
            SandboxPolicy::from_config(Some(&docker_with(vec![file_cred()]))).expect("a policy");
        let agent_command = vec!["cursor-agent".to_string()];
        let workdir = Path::new("/home/seller/.maxplayer/seller-jobs/job1");
        let collided = vec![
            ("CURSOR_AUTH_TOKEN".to_string(), "from-another-source".to_string()),
            ("CURSOR_AUTH_TOKEN".to_string(), "the-placeholder".to_string()),
        ];

        let error = policy
            .launch(&agent_command, &job(workdir, &collided))
            .expect_err("a name set twice must be refused");
        assert!(
            error.to_string().contains("CURSOR_AUTH_TOKEN"),
            "the error must name the variable: {error}"
        );

        // One claimant launches, so the guard is not refusing every containment launch.
        let clean = vec![("CURSOR_AUTH_TOKEN".to_string(), "the-placeholder".to_string())];
        policy.launch(&agent_command, &job(workdir, &clean)).expect("one claimant launches");

        // INERTNESS, asserted rather than argued: a seat with no `file_credentials` iterates
        // nothing, so the identical duplicate launches exactly as it does today. This guard cannot
        // change a launch that works now.
        SandboxPolicy::from_config(Some(&docker_with(Vec::new())))
            .expect("a policy with no file credentials")
            .launch(&agent_command, &job(workdir, &collided))
            .expect("no file credentials ⇒ the guard is inert");
    }

    // A host executor is already a child of the daemon and inherits its whole environment, so
    // forwarding there would be a no-op that only lengthened the argv.
    #[test]
    fn a_host_executor_forwards_nothing_because_it_inherits_everything() {
        let always_set = |_: &str| Some("value".to_owned());
        assert!(forwarded_agent_env_from(&SandboxPolicy::passthrough(), always_set).is_empty());
        assert!(
            forwarded_agent_env_from(&SandboxPolicy::wrapped(argv(&["bwrap"])), always_set).is_empty()
        );
    }

    // `[sandbox] forward_env` serves a custom preset whose CLI reads a name the built-in set cannot
    // know. Repeating a built-in name must not double the `-e`.
    #[test]
    fn operator_named_env_extends_the_allowlist_without_duplicating_it() {
        let env = |key: &str| match key {
            "ANTHROPIC_API_KEY" => Some("sk-ant-xxx".to_owned()),
            "MY_AGENT_TOKEN" => Some("custom".to_owned()),
            _ => None,
        };
        let policy = SandboxPolicy::docker(DockerPolicy {
            image: "img".into(),
            forward_env: vec!["MY_AGENT_TOKEN".into(), "ANTHROPIC_API_KEY".into()],
            runtime: None,
            network: None,
            proxy_ports: None,
            file_credentials: Vec::new(),
            mcp_tools: Vec::new(),
            dns_servers: Vec::new(),
            container_delivery: None,
        });
        let carried = forwarded_agent_env_from(&policy, env);
        let names: Vec<&str> = carried.iter().map(|(k, _)| k.as_str()).collect();

        assert!(names.contains(&"MY_AGENT_TOKEN"), "{names:?}");
        assert_eq!(
            names.iter().filter(|n| **n == "ANTHROPIC_API_KEY").count(),
            1,
            "a built-in repeated by the operator must appear once: {names:?}"
        );
    }

    // The forwarded pairs must reach the container as real `-e` flags, or the allowlist is theatre.
    #[test]
    fn forwarded_env_reaches_the_container_argv() {
        let policy = SandboxPolicy::docker(DockerPolicy {
            image: "maxplayer-sandbox:latest".into(),
            forward_env: Vec::new(),
            runtime: None,
            network: None,
            proxy_ports: None,
            file_credentials: Vec::new(),
            mcp_tools: Vec::new(),
            dns_servers: Vec::new(),
            container_delivery: None,
        });
        let env = vec![("ANTHROPIC_API_KEY".to_string(), "sk-ant-xxx".to_string())];
        let launch = policy
            .launch(&argv(&["claude-agent-acp"]), &job(Path::new("/w"), &env))
            .expect("command");
        assert!(
            windowed(&launch.args, &["-e", "ANTHROPIC_API_KEY=sk-ant-xxx"]),
            "the credential must cross as a -e flag: {:?}",
            launch.args
        );
    }

    // ── Credential containment red-prove (#647 acceptance #2) ────────────────────────────────────

    // A SYNTHETIC stand-in for a real model credential — never a real key (#647 discipline). Vendor
    // prefix + length so it is realistic, with an obvious `SYNTHETIC` marker so no reader mistakes it.
    // One distinct synthetic "real" credential per CONTAINED variable (never a real key). Each carries
    // an obvious `SYNTHETIC` marker and a per-var tag so a leak names which one leaked.
    #[cfg(feature = "acp")]
    const SYNTHETIC_REALS: &[(&str, &str)] = &[
        ("ANTHROPIC_API_KEY", "sk-ant-api03-SYNTHETICreal-apikey-000000000000000000000000000000000000000000AA"),
        ("ANTHROPIC_AUTH_TOKEN", "sk-ant-SYNTHETICreal-authtoken-00000000000000000000000000000000000000000000"),
        ("CLAUDE_CODE_OAUTH_TOKEN", "sk-ant-oat01-SYNTHETICreal-oauth-00000000000000000000000000000000000000AA"),
        ("OPENAI_API_KEY", "sk-SYNTHETICreal-openai-00000000000000000000000000"),
    ];

    // The entire container view of a launch: the program plus every argument, as one searchable list.
    #[cfg(feature = "acp")]
    fn container_view(launch: &AgentLaunch) -> Vec<String> {
        let mut view = vec![launch.program.clone()];
        view.extend(launch.args.iter().cloned());
        view
    }

    // RED-PROVE, the FAILING half. Today every credential is forwarded verbatim as `-e VAR=<real>`, so
    // the container view CONTAINS each secret — the exact state the containment removes. Asserting the
    // leak here proves the green test below is not vacuous: strip the containment and the "absent"
    // assertions go red.
    #[cfg(feature = "acp")]
    #[test]
    fn todays_forwarding_leaks_every_real_credential_into_the_container_view() {
        let policy = SandboxPolicy::docker(DockerPolicy {
            image: "maxplayer-sandbox:latest".into(),
            forward_env: Vec::new(),
            runtime: None,
            network: None,
            proxy_ports: None,
            file_credentials: Vec::new(),
            mcp_tools: Vec::new(),
            dns_servers: Vec::new(),
            container_delivery: None,
        });
        let forwarded: Vec<(String, String)> =
            SYNTHETIC_REALS.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        let launch = policy
            .launch(&argv(&["claude-agent-acp"]), &job(Path::new("/w"), &forwarded))
            .expect("launch");
        let view = container_view(&launch);
        for (var, real) in SYNTHETIC_REALS {
            assert!(
                view.iter().any(|s| s.contains(real)),
                "precondition: today's -e forwarding must leak {var}, else the red-prove is vacuous"
            );
        }
    }

    // RED-PROVE, the PASSING half (#647 acceptance #2, extended to ALL contained vars). With
    // containment NONE of the four real credentials appears anywhere in the container view — not in its
    // own variable, and not in an operator-added forward_env var that carried the same secret — while
    // each variable carries a distinct format-plausible placeholder, both vendor base URLs are routed
    // to the proxy, and the host-gateway pinhole is opened.
    #[cfg(feature = "acp")]
    #[test]
    fn contained_launch_keeps_every_real_credential_out_of_the_container_view() {
        let policy = SandboxPolicy::docker(DockerPolicy {
            image: "maxplayer-sandbox:latest".into(),
            forward_env: Vec::new(),
            runtime: None,
            network: None,
            proxy_ports: None,
            file_credentials: Vec::new(),
            mcp_tools: Vec::new(),
            dns_servers: Vec::new(),
            container_delivery: None,
        });
        // All four credentials, an operator var carrying one of the secrets (must be scrubbed too), and
        // both vendor base URLs (the overrides must replace, not append).
        let mut forwarded: Vec<(String, String)> =
            SYNTHETIC_REALS.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        let openai_real = SYNTHETIC_REALS[3].1;
        forwarded.push(("MY_AGENT_TOKEN".to_string(), openai_real.to_string()));
        forwarded.push(("ANTHROPIC_BASE_URL".to_string(), "https://api.anthropic.com".to_string()));
        forwarded.push(("OPENAI_BASE_URL".to_string(), "https://api.openai.com".to_string()));

        // Mint a distinct placeholder per credential and drive the container-facing rewrite the same
        // way `start_credential_containment` does.
        let base_url = "http://host.docker.internal:54321";
        let placeholders: Vec<(String, String)> = SYNTHETIC_REALS
            .iter()
            .map(|(var, _)| (var.to_string(), format!("ph-{var}-000")))
            .collect();
        let substitutions: Vec<(String, String)> = SYNTHETIC_REALS
            .iter()
            .zip(&placeholders)
            .map(|((_, real), (_, ph))| (real.to_string(), ph.clone()))
            .collect();
        let contained = contain_env_values(
            &forwarded,
            &substitutions,
            &["ANTHROPIC_BASE_URL", "OPENAI_BASE_URL"],
            base_url,
        );

        let launch = policy
            .launch(&argv(&["claude-agent-acp"]), &job(Path::new("/w"), &contained))
            .expect("launch");
        let view = container_view(&launch);

        // No real credential survives anywhere in the container view.
        for (var, real) in SYNTHETIC_REALS {
            for element in &view {
                assert!(
                    !element.contains(real),
                    "real credential {var} leaked into the container view: {element}"
                );
            }
        }
        // Each credential variable now carries its placeholder.
        for (var, ph) in &placeholders {
            let pair = format!("{var}={ph}");
            assert!(
                windowed(&launch.args, &["-e", pair.as_str()]),
                "{var} must carry its placeholder: {:?}",
                launch.args
            );
        }
        // The operator var that carried the OpenAI secret is scrubbed to the OpenAI placeholder.
        let openai_ph = &placeholders[3].1;
        let operator = format!("MY_AGENT_TOKEN={openai_ph}");
        assert!(
            windowed(&launch.args, &["-e", operator.as_str()]),
            "an operator var carrying a secret must be scrubbed: {:?}",
            launch.args
        );
        // Both vendor base URLs point at the proxy, each exactly once (overridden, not appended).
        for base_env in ["ANTHROPIC_BASE_URL", "OPENAI_BASE_URL"] {
            let pair = format!("{base_env}={base_url}");
            assert!(windowed(&launch.args, &["-e", pair.as_str()]), "{base_env} must route to the proxy");
            assert_eq!(
                launch.args.iter().filter(|a| a.starts_with(&format!("{base_env}="))).count(),
                1,
                "{base_env} must be overridden in place, not duplicated: {:?}",
                launch.args
            );
        }
        assert!(
            windowed(&launch.args, &["--add-host", "host.docker.internal:host-gateway"]),
            "the host-gateway pinhole must be opened: {:?}",
            launch.args
        );
    }

    // A docker launch that carries no proxy alias opens no host-gateway pinhole — the flag is added
    // only when something references the alias (cleancut: no inert flags).
    #[cfg(feature = "acp")]
    #[test]
    fn docker_launch_without_containment_opens_no_pinhole() {
        let policy = SandboxPolicy::docker(DockerPolicy {
            image: "img".into(),
            forward_env: Vec::new(),
            runtime: None,
            network: None,
            proxy_ports: None,
            file_credentials: Vec::new(),
            mcp_tools: Vec::new(),
            dns_servers: Vec::new(),
            container_delivery: None,
        });
        let launch = policy
            .launch(&argv(&["claude-agent-acp"]), &job(Path::new("/w"), &[]))
            .expect("launch");
        assert!(
            !launch.args.iter().any(|a| a == "--add-host"),
            "no alias referenced ⇒ no --add-host: {:?}",
            launch.args
        );
    }

    // The scope-gap detector (#647 P2): every KNOWN credential var is contained, so only an
    // operator-added forward_env var the daemon cannot recognize is flagged; a known credential named
    // in forward_env is not; a non-docker policy reports nothing (host inherits, no container).
    #[test]
    fn uncontained_forwarded_credentials_flags_only_unrecognized_operator_vars() {
        let docker = |forward_env: Vec<String>| {
            SandboxPolicy::docker(DockerPolicy {
                image: "img".into(),
                forward_env,
                runtime: None,
                network: None,
                proxy_ports: None,
                file_credentials: Vec::new(),
                mcp_tools: Vec::new(),
                dns_servers: Vec::new(),
                container_delivery: None,
            })
        };
        // Operator forwards an unknown var (set), a known credential (contained), and a blank one.
        let policy = docker(vec![
            "MY_AGENT_TOKEN".into(),
            "OPENAI_API_KEY".into(), // a KNOWN credential — contained, must NOT be flagged
            "BLANK_VAR".into(),
        ]);
        let env = |key: &str| match key {
            "MY_AGENT_TOKEN" => Some("operator-secret".to_owned()),
            "OPENAI_API_KEY" => Some("sk-real".to_owned()),
            "BLANK_VAR" => Some("  ".to_owned()), // set-but-blank must not count
            _ => None,
        };
        assert_eq!(uncontained_forwarded_credentials(&policy, env), vec!["MY_AGENT_TOKEN".to_owned()]);
        // No operator extras ⇒ nothing to warn about even with every known credential set.
        let all_known = |key: &str| is_contained_credential(key, &[]).then(|| "real".to_owned());
        assert!(uncontained_forwarded_credentials(&docker(Vec::new()), all_known).is_empty());
        // A non-docker policy forwards nothing into a container ⇒ never flagged.
        assert!(uncontained_forwarded_credentials(
            &SandboxPolicy::passthrough(),
            |_| Some("set".to_owned())
        )
        .is_empty());
    }

    // A docker seat with no `image` set DEFAULTS to the binary-owned GHCR ref (issue #792 phase 3):
    // it resolves instead of failing closed, and that exact ref appears in the docker run argv, so a
    // fresh seller who sets only `mode = "docker"` gets a working container. An explicit image still
    // wins; an absent config is still pass-through.
    #[test]
    fn from_config_defaults_docker_image_when_unset() {
        use crate::home::{SandboxConfig, SandboxMode};
        let base = SandboxConfig {
            mode: SandboxMode::Docker,
            ..Default::default()
        };
        // docker with no image ⇒ resolves to the default, NOT an error.
        let policy = SandboxPolicy::from_config(Some(&base)).expect("defaults the image");
        assert_eq!(policy.docker_image(), Some(DEFAULT_SANDBOX_IMAGE));
        // The default ref is the version-pinned GHCR image this build owns.
        assert_eq!(
            DEFAULT_SANDBOX_IMAGE,
            concat!("ghcr.io/makeprisms/maxplayer-sandbox:v", env!("CARGO_PKG_VERSION")),
        );
        // The default ref must actually reach the docker run argv the ACP driver spawns.
        let launch = policy
            .launch(&argv(&["claude-agent-acp"]), &job(Path::new("/w"), &[]))
            .expect("command");
        assert!(
            launch.args.iter().any(|a| a == DEFAULT_SANDBOX_IMAGE),
            "default image ref {DEFAULT_SANDBOX_IMAGE:?} must appear in argv: {:?}",
            launch.args,
        );
        // A blank image is treated as unset and defaults too.
        let blank = SandboxConfig { image: Some("   ".into()), ..base.clone() };
        assert_eq!(
            SandboxPolicy::from_config(Some(&blank)).expect("ok").docker_image(),
            Some(DEFAULT_SANDBOX_IMAGE),
        );
        // An explicit image still wins over the default.
        let complete = SandboxConfig { image: Some("img".into()), ..base };
        assert_eq!(
            SandboxPolicy::from_config(Some(&complete)).expect("ok").docker_image(),
            Some("img"),
        );
        // Absent config ⇒ pass-through.
        assert!(SandboxPolicy::from_config(None).expect("ok").is_passthrough());
    }

    // Does `haystack` contain `needle` as a contiguous run? (argv flag/value adjacency check.)
    fn windowed(haystack: &[String], needle: &[&str]) -> bool {
        haystack
            .windows(needle.len())
            .any(|w| w.iter().zip(needle).all(|(a, b)| a == b))
    }

    // END-TO-END: actually run the docker launch and prove the isolation property. Gated on
    // `MAXPLAYER_SANDBOX_DOCKER_E2E=1` (and needs a docker daemon + a base image with a shell), so it is
    // a no-op in CI/unit runs and runs only where docker is available. The probe stands in for the
    // agent: it tries to read a secret placed under the host $MAXPLAYER_HOME (which is a PARENT of the
    // mounted workdir) and writes its verdict + a file into the workdir.
    #[test]
    fn docker_run_hides_maxplayer_home_and_persists_workdir_output() {
        if std::env::var("MAXPLAYER_SANDBOX_DOCKER_E2E").as_deref() != Ok("1") {
            return; // docker-dependent; skipped unless explicitly enabled
        }
        let image = std::env::var("MAXPLAYER_SANDBOX_E2E_IMAGE").unwrap_or_else(|_| "alpine:latest".into());

        // Host layout: <home>/wallet.secret (the thing to protect) and <home>/seller-jobs/job1 (the
        // ONLY directory the container mounts). workdir is a child of the sensitive home.
        let home = std::env::temp_dir().join(format!("maxplayer-e2e-{}", std::process::id()));
        let workdir = home.join("seller-jobs").join("job1");
        std::fs::create_dir_all(&workdir).expect("mkdir workdir");
        std::fs::write(home.join("wallet.secret"), b"SEED PHRASE").expect("write secret");

        // Probe: cat the secret by its HOST absolute path (absent in the container) and via the
        // container root (`/work/..`); either success would be a LEAK. Then write into the workdir.
        let probe = format!(
            "if cat '{}' 2>/dev/null || cat /work/../wallet.secret 2>/dev/null; then echo LEAKED; \
             else echo ISOLATED; fi > /work/verdict.txt; echo hello > /work/wrote.txt",
            home.join("wallet.secret").display()
        );
        let agent_command = argv(&["sh", "-c", &probe]);
        let policy =
            SandboxPolicy::docker(DockerPolicy {
                image,
                forward_env: Vec::new(),
                runtime: None,
                network: None,
                proxy_ports: None,
                file_credentials: Vec::new(),
                mcp_tools: Vec::new(),
                dns_servers: Vec::new(),
                container_delivery: None,
            });
        let job = JobLaunch {
            workdir: &workdir,
            env: &[],
            uid: unsafe { libc::getuid() },
            gid: unsafe { libc::getgid() },
            netns: None,
            mcp_servers: &[],
            resolv_conf: None,
        };
        let launch = policy.launch(&agent_command, &job).expect("docker launch");

        let status = std::process::Command::new(&launch.program)
            .args(&launch.args)
            .status()
            .expect("run docker");
        assert!(status.success(), "docker run exited non-zero");

        // $MAXPLAYER_HOME was unreadable in the container, and the workdir write persisted to the host.
        let verdict = std::fs::read_to_string(workdir.join("verdict.txt")).expect("verdict");
        assert_eq!(verdict.trim(), "ISOLATED", "the container could reach $MAXPLAYER_HOME");
        assert_eq!(
            std::fs::read_to_string(workdir.join("wrote.txt")).expect("wrote").trim(),
            "hello",
            "workdir output did not land on the host for the snapshot"
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    // The seller-side receipt-preimage delivery discriminator is DERIVED from the typed
    // `GitDelivery` ("fork"), not a hardcoded label — buyer and seller agree by construction.
    #[test]
    fn seller_delivery_kind_derives_fork_from_typed_delivery() {
        let kind = seller_delivery_kind(
            "https://relay.example/git/job.git",
            "maxplayer/abcd1234",
            &"a".repeat(40),
        )
        .expect("commit delivery types");
        assert_eq!(kind, crate::receipt::DeliveryKind::Fork);
        assert_eq!(kind.as_str(), "fork");
    }

    #[cfg(feature = "acp")]
    #[test]
    fn response_timeout_is_classified_by_its_typed_timer_source() {
        use crate::driver::DriverError;
        use crate::engine::EngineError;

        let deadline = classify_run_error(
            EngineError::Driver(DriverError::ResponseTimeout { request_id: 3 }),
            AgentRunTimeout::JobDeadline {
                remaining: Duration::from_secs(60),
                deadline_unix: 1_000,
            },
        );
        assert!(matches!(deadline, ExecError::DeadlineExceeded));
        assert_eq!(
            deadline.to_string(),
            "job deadline reached while the agent was still running"
        );

        // The same driver timer is a health failure under the independently bounded self-probe.
        // This guards against exempting genuine probe timeouts from the existing drop rule.
        let probe = classify_run_error(
            EngineError::Driver(DriverError::ResponseTimeout { request_id: 7 }),
            AgentRunTimeout::HarnessProbe(Duration::from_secs(120)),
        );
        // Typed apart from a generic agent error so the pre-advertise gate can retry a silent turn
        // instead of reading it as a launcher that never ran (report rpt_…8H96W94M).
        assert!(matches!(
            probe,
            ExecError::ProbeIdle { request_id: 7, idle } if idle == Duration::from_secs(120)
        ));
        assert!(probe.to_string().contains("ACP request 7 timed out"));
    }

    // The ACP timeout is unified with `--job-timeout-secs` — one deadline.
    #[test]
    fn unified_job_timeout_is_the_remaining_deadline_not_a_hardcoded_constant() {
        // The effective timeout is strictly the remaining window to the job's deadline.
        assert_eq!(unified_job_timeout(1_000, 940), Duration::from_secs(60));
        assert_eq!(unified_job_timeout(1_000, 100), Duration::from_secs(900));
        // Two different deadlines ⇒ two different timeouts — proves it is DERIVED from the
        // deadline, not a fixed 300s that could override or conflict with `--job-timeout-secs`.
        assert_ne!(
            unified_job_timeout(1_000, 940),
            unified_job_timeout(1_000, 100)
        );
        assert_ne!(unified_job_timeout(1_000, 940), Duration::from_secs(300));
        // At/past the deadline ⇒ ZERO (fail cleanly at the deadline, never hang, never wrap).
        assert_eq!(unified_job_timeout(1_000, 1_000), Duration::ZERO);
        assert_eq!(unified_job_timeout(1_000, 5_000), Duration::ZERO);
    }

    // A transient agent error is retried WITHIN the deadline; feedback-kind is published only after
    // the attempt budget or the deadline is spent.
    #[tokio::test]
    async fn retry_recovers_from_a_transient_error_within_the_deadline() {
        use std::cell::Cell;
        let attempts = Cell::new(0u32);
        // Deadline far away ⇒ never the limiter; a transient first error must be retried, NOT burn
        // the claim (publish feedback) while the deadline still has room.
        let out = run_agent_with_retry(u64::MAX, 3, || 0, |attempt| {
            attempts.set(attempt);
            async move {
                if attempt < 2 {
                    Err(ExecError::Agent("transient".into()))
                } else {
                    Ok::<AgentRunReport, ExecError>(AgentRunReport::default())
                }
            }
        })
        .await;
        assert!(out.is_ok(), "transient error retried within deadline, not fatal: {out:?}");
        assert_eq!(attempts.get(), 2, "retried once, then succeeded");
    }

    #[tokio::test]
    async fn retry_exhausts_bounded_attempts_then_surfaces_the_error() {
        use std::cell::Cell;
        let attempts = Cell::new(0u32);
        // Deadline never the limiter (u64::MAX) — only the attempt budget stops the loop.
        let out = run_agent_with_retry(u64::MAX, 3, || 0, |attempt| {
            attempts.set(attempt);
            async move { Err::<AgentRunReport, ExecError>(ExecError::Agent("always".into())) }
        })
        .await;
        assert!(out.is_err(), "exhausted retries ⇒ error so caller publishes feedback-kind");
        assert_eq!(attempts.get(), 3, "bounded to the attempt budget");
    }

    #[tokio::test]
    async fn retry_past_deadline_makes_one_attempt_then_surfaces_the_error() {
        use std::cell::Cell;
        let attempts = Cell::new(0u32);
        // `now` (5_000) is already past the deadline (1_000) ⇒ no retry budget at all: one attempt,
        // then the error surfaces so the caller publishes feedback-kind.
        let out = run_agent_with_retry(1_000, 3, || 5_000, |attempt| {
            attempts.set(attempt);
            async move { Err::<AgentRunReport, ExecError>(ExecError::Agent("late".into())) }
        })
        .await;
        assert!(out.is_err(), "past deadline ⇒ error (caller publishes feedback-kind)");
        assert_eq!(attempts.get(), 1, "no retry once the deadline has passed");
    }

    // The seller appends explicit, secret-free delivery instructions.
    #[test]
    fn composed_prompt_carries_task_and_owned_delivery_instructions() {
        let remote = "https://relay.example/git/abc.git";
        let prompt = compose_agent_prompt("build a widget", remote, 1_800_000_123, None, None, true, false);
        // The original task stays up front.
        assert!(prompt.starts_with("build a widget"), "task preserved: {prompt}");
        // Explicit, seller-owned delivery instructions are appended.
        assert!(prompt.contains("binary files"));
        assert!(prompt.contains("explicit human acceptance"));
        assert!(prompt.contains("symlinks or submodules"));
        assert!(prompt.contains("DELIVERY"), "has a delivery section: {prompt}");
        assert!(prompt.contains("git"), "delivery is via git: {prompt}");

        // The instructions must describe what `snapshot_delivery_at` ACTUALLY delivers: the final
        // worktree, staged with `add_all`. Telling an agent its commits are the deliverable is
        // false — the snapshot takes `base_oid = None`, so the agent's commits are orphaned by the
        // delivery commit and never pushed.
        assert!(
            prompt.contains("FINAL STATE OF YOUR CURRENT WORKING DIRECTORY"),
            "names the worktree as the deliverable: {prompt}"
        );
        assert!(
            !prompt.contains("Anything not committed to git will not be delivered"),
            "must NOT claim uncommitted work is undelivered — `add_all` delivers it: {prompt}"
        );
        // `add_all` uses IndexAddOption::DEFAULT, which honours .gitignore, so an agent that
        // ignores its own output loses it silently. That has to be said where the agent can read it.
        assert!(
            prompt.contains(".gitignore"),
            "warns that ignored files are not delivered: {prompt}"
        );
        assert!(
            prompt.contains(remote),
            "names the bound remote so delivery is not guessed: {prompt}"
        );
        // Public prompt text — never embeds a secret.
        let lower = prompt.to_lowercase();
        assert!(!prompt.contains("nsec"), "no nostr secret key");
        assert!(!lower.contains("private key"), "no private key");
        assert!(!lower.contains("secret"), "no secret material");
    }

    // #685: the preamble must carry THIS JOB'S OWN VALUES, not fixed prose. Two different jobs are
    // composed and each is checked for its own values AND for the absence of the other's — a
    // hardcoded constant cannot satisfy both halves, which is what makes this a value check rather
    // than a prose check.
    #[test]
    fn preamble_carries_this_jobs_own_values_and_never_invites_refusal() {
        let remote_a = "https://relay.example/git/aaa.git";
        let remote_b = "https://relay.example/git/bbb.git";
        // Composed WITH a declared output type (#686) so every check below — the wrap-seam
        // instruments and the refusal ban especially — covers that line too, not only the #685 text.
        let a = compose_agent_prompt("task A", remote_a, 1_800_000_123, Some("text/plain"), None, true, false);
        let b = compose_agent_prompt(
            "task B",
            remote_b,
            1_900_000_456,
            Some("application/json"),
            None,
            true,
            false,
        );

        // Identity, deadline and boundaries are present at all — the three things #685 adds.
        for prompt in [&a, &b] {
            assert!(
                prompt.contains("maxplayer marketplace"),
                "identity present: {prompt}"
            );
            assert!(prompt.contains("DEADLINE:"), "deadline stated: {prompt}");
            assert!(prompt.contains("BOUNDARIES:"), "boundaries stated: {prompt}");
            // The preamble's sentences span `\`-continuations in the source, and each one swallows
            // the newline AND the next line's indentation. Both failure modes are silent, and they
            // need different instruments:
            //
            // - a DOUBLED space is caught totally, at every seam that exists or is ever added,
            //   because our composed text contains no legitimate double space. This test's task
            //   strings have none either, so any hit came from the seams.
            // - a LOST space concatenates two words, which no general rule sees — so the joined
            //   phrases are named, one per seam I introduced.
            //
            // Without these, a rewrap ships as mangled prose that only the hired agent ever reads.
            assert!(
                !prompt.contains("  "),
                "no doubled space at any source-wrap seam: {prompt}"
            );
            for joined in [
                "It applies to how you carry out the task above",
                "A buyer posted the task above",
                "and the buyer settles payment when your work is delivered",
                "may never be delivered",
                "Work only inside it",
                "or any file outside this directory",
                "on the offer, so produce the deliverable in that form",
                "cannot contain — a PID or pidfile captured at start",
                "never `pgrep -f` on a substring of your own command line",
                "so a compiler, runtime or CLI your task needs may be absent",
                "the container is yours alone and is discarded when the job ends",
                "an unprivileged user with no sudo and no capabilities",
                "install under `$HOME` instead, and never into the job directory",
                "where it would become part of your deliverable. Use a user-local installer",
                "such as rustup, `pip install --user`, or `npm install -g`",
                "with a prefix under `$HOME`. Downloading a tool is permitted",
                "even when the task says it is offline: offline means",
                "not that installing tools is off-limits. Never conclude",
                "name the command you ran and its exact error in your output and carry on",
                "worth more to the buyer than a deadline spent hiding one.",
            ] {
                assert!(
                    prompt.contains(joined),
                    "preamble joins cleanly across a source wrap ({joined:?}): {prompt}"
                );
            }
        }

        // Each job's own task, deadline epoch and bound remote appear; the other job's do not.
        assert!(a.contains("task A") && a.contains("aaa.git"), "job A values: {a}");
        assert!(b.contains("task B") && b.contains("bbb.git"), "job B values: {b}");
        assert!(a.contains("1800000123"), "job A's exact deadline epoch: {a}");
        assert!(b.contains("1900000456"), "job B's exact deadline epoch: {b}");
        assert!(!a.contains("1900000456"), "not the other job's deadline: {a}");
        assert!(!a.contains("bbb.git"), "not the other job's remote: {a}");

        // The deadline VALUE reaches the text: hold every other input fixed and only it varies.
        let early = compose_agent_prompt("t", "r", 1_000_000_001, None, None, true, false);
        let late = compose_agent_prompt("t", "r", 1_000_000_002, None, None, true, false);
        assert_ne!(
            early, late,
            "the deadline argument must reach the prompt, not be dropped"
        );

        // ⛔ #685 excludes a refusal instruction: today a refusal either quarantines the harness or
        // mints a sentinel and gets PAID, so inviting one before the pre-money seam handles it
        // means paying for refusals. Asserted, not merely omitted — an omission leaves no trace
        // and the next hand re-adds it.
        let lower = a.to_lowercase();
        for banned in ["refuse", "decline", "you may reject", "if you cannot"] {
            assert!(
                !lower.contains(banned),
                "must not invite refusal (found {banned:?}): {a}"
            );
        }
    }

    // TOOTH (§6.4) — the inline-answer MARKER reaches the hired agent, as the exact token the
    // seller matches on.
    //
    // The marker is the whole gate on inline delivery: a reply without it is never delivered and
    // never paid. So an agent that is never told the token cannot be paid for an answer at all,
    // and the feature is silently dead. Asserting the constant (not a copy of its text) is what
    // keeps the prompt and the matcher from drifting apart.
    //
    // Bite (measured): drop the ANSWER JOBS block from `compose_agent_prompt` and this goes red.
    #[test]
    fn the_inline_answer_marker_reaches_the_prompt() {
        let prompt = compose_agent_prompt("t", "r", 1_000, None, None, true, false);
        assert!(
            prompt.contains(crate::engine::INLINE_ANSWER_MARKER),
            "the agent must be told the exact marker the seller matches on: {prompt}"
        );
    }

    // TOOTH (#686) — the buyer's DECLARED OUTPUT TYPE reaches the hired agent, as a VALUE.
    //
    // The offer's `output` tag is mandatory on ingest and is a MIME / output type, but until this
    // change it stopped at the parsed offer: the agent was never told what form the buyer asked for.
    // Two prompts are composed with EVERY other input held fixed and only the output type varying,
    // and each is checked for its own value AND for the absence of the other's — a hardcoded string
    // (or a dropped argument) cannot satisfy both halves.
    //
    // Bite (measured): pass `None` for `declared_output` inside `compose_agent_prompt`, or drop
    // `{output_section}` from the format string, and this test goes red on the first assertion.
    #[test]
    fn the_declared_output_type_reaches_the_prompt_and_absence_states_nothing() {
        let json = compose_agent_prompt("t", "r", 1_000, Some("application/json"), None, true, false);
        let plain = compose_agent_prompt("t", "r", 1_000, Some("text/plain"), None, true, false);

        assert!(
            json.contains("application/json"),
            "the declared output type must reach the prompt: {json}"
        );
        assert!(
            !json.contains("text/plain"),
            "not some other job's output type: {json}"
        );
        assert!(
            plain.contains("text/plain"),
            "the declared output type must reach the prompt: {plain}"
        );
        assert_ne!(
            json, plain,
            "the output-type argument must reach the prompt, not be dropped"
        );
        assert!(
            json.contains("DECLARED OUTPUT TYPE:"),
            "it is stated as the buyer's declared output type, so the agent can tell whose fact it \
             is: {json}"
        );

        // The task stays FIRST — our own prose never pushes the buyer's instructions down.
        assert!(json.starts_with("t\n\n"), "task still first: {json}");

        // ABSENT ⇒ SILENT, byte-for-byte. An offer recorded before the column existed declares no
        // output type, and stating a default would put a fact in the prompt no buyer ever gave.
        let absent = compose_agent_prompt("t", "r", 1_000, None, None, true, false);
        assert!(
            !absent.contains("DECLARED OUTPUT TYPE"),
            "no declared type ⇒ nothing stated: {absent}"
        );
        // Blank is absence too (a whitespace-only tag value states nothing), so it lands on the
        // very same bytes rather than on an empty "DECLARED OUTPUT TYPE: ." line.
        assert_eq!(
            compose_agent_prompt("t", "r", 1_000, Some("   "), None, true, false),
            absent,
            "a blank output type states nothing, exactly as an absent one does"
        );

        // ⛔ NOT ENFORCEMENT (#686 scope): the prompt STATES the type, and states that the task
        // wins if the two disagree. Nothing here invites the agent to refuse over a format — the
        // refusal ban asserted in the test above covers this line because it is composed with an
        // output type set.
        assert!(
            json.contains("The task above wins where the two disagree."),
            "the buyer's task, not our tag, is authoritative: {json}"
        );
    }

    // TOOTH (#731) — the preamble warns the hired agent off self-matching process waiters.
    //
    // A waiter whose command line CONTAINS the substring it greps for (`pgrep -f "cargo test …"`)
    // matches sibling waiters forever. Measured on a live seller: after the job had already failed,
    // 6 processes matched the needle, 0 real cargo, 0 real rustc. Daemon cleanup tolerates leaking
    // a grandchild ("recoverable"), which is true for mortal grandchildren; a self-matching waiter
    // is not mortal. The preamble is the only place this reaches: it is agent-authored shell.
    // Daemon-side reaping is #733, not this change.
    //
    // Bite: drop the BOUNDARIES bullet, and the first assertion goes red.
    // TOOTH (field report, seat io-seller-5d1636c9, v0.6.1 docker) — where nix WORKS in the job
    // environment, TOOLING names `nix shell` as the way to get ANY missing tool, flake or not.
    //
    // The old text offered nix only "when the project ships a flake", and every swarm job starts
    // in an empty directory, so agents fell through to rustup / `pip install --user` (no curl, no
    // python in the image), found no compiler, and stopped in two minutes of a 40–60 minute window.
    // Composed twice with every other input fixed and only `nix_available` varying, so a hardcoded
    // string (or a dropped argument) cannot satisfy both halves.
    //
    // Bite: make `install_route` ignore `nix_available` (either arm) in `compose_agent_prompt`, and
    // this goes red. The boot-to-prompt wiring has its own teeth in `seller_node::run`.
    #[test]
    fn tooling_names_nix_shell_for_any_missing_tool_only_where_nix_works() {
        let with_nix = compose_agent_prompt("t", "r", 1_000, None, None, true, true);
        let without = compose_agent_prompt("t", "r", 1_000, None, None, true, false);
        let tooling = |prompt: &str| -> String {
            prompt
                .split("TOOLING: ")
                .nth(1)
                .and_then(|rest| rest.split("\n---\n").next())
                .expect("TOOLING paragraph")
                .to_owned()
        };
        let (with_nix_t, without_t) = (tooling(&with_nix), tooling(&without));

        // nix seat: the generic `nix shell` route, needing no flake, with real package names.
        assert!(with_nix_t.contains(" shell nixpkgs#gcc nixpkgs#python3 --command "), "{with_nix_t}");
        assert!(with_nix_t.contains("no flake is needed"), "{with_nix_t}");
        assert!(
            with_nix_t.contains("--extra-experimental-features 'nix-command flakes'"),
            "the command must work on a host nix whose config does not enable flakes: {with_nix_t}"
        );
        // …and none of the installers the sandbox image cannot run.
        for dead in ["rustup", "pip install --user"] {
            assert!(!with_nix_t.contains(dead), "nix seat must not suggest {dead:?}: {with_nix_t}");
        }

        // No-nix seat: never told to use a nix it does not have.
        assert!(!without_t.contains("nix"), "no-nix seat must not name nix: {without_t}");
        assert!(without_t.contains("user-local installer"), "{without_t}");

        // Both: offline is not a reason to skip installing, and an obstacle is named WITH its error.
        for t in [&with_nix_t, &without_t] {
            assert!(t.contains("permitted even when the task says it is offline"), "{t}");
            assert!(t.contains("Never conclude a tool is unavailable before you have tried"), "{t}");
            assert!(t.contains("its exact error"), "{t}");
        }
        // The nix text joins cleanly across its source-wrap seams (see the preamble test).
        assert!(!with_nix.contains("  "), "no doubled space at any wrap seam: {with_nix}");
        for joined in [
            "fetches prebuilt packages from cache.nixos.org, so use it",
            "naming the packages you need",
            "(other packages: nixpkgs#cargo, nixpkgs#procps",
            "so fetch everything you need in one call at the start",
            "prefer `nix develop` instead. Downloading a tool",
        ] {
            assert!(with_nix.contains(joined), "joins cleanly ({joined:?}): {with_nix}");
        }
    }

    #[test]
    fn preamble_warns_off_self_matching_process_waiters() {
        let prompt = compose_agent_prompt("t", "r", 1_000, None, None, true, false);
        let boundaries = prompt
            .split("BOUNDARIES:\n")
            .nth(1)
            .and_then(|rest| rest.split("\n---\n").next())
            .expect("BOUNDARIES section");

        assert!(
            boundaries.contains("never `pgrep -f`"),
            "forbids pgrep -f, the self-matching waiter: {prompt}"
        );
        assert!(
            boundaries.contains("`pgrep -x`"),
            "names pgrep -x as the exact-name alternative: {prompt}"
        );
        assert!(
            boundaries.contains("pidfile"),
            "names a pidfile captured at start as a match the waiter cannot contain: {prompt}"
        );
        assert!(
            boundaries.contains("cannot contain"),
            "states the invariant — match something the waiter itself cannot contain: {prompt}"
        );
    }

    #[test]
    fn seller_exec_metadata_is_harness_generic_public_and_absent_stays_absent() {
        let value = |tags: &[TagSpec], name: &str| -> Option<String> {
            tags.iter()
                .find(|tag| tag.first() == Some(name))
                .and_then(|tag| tag.value().map(str::to_owned))
        };

        // claude ⇒ side-channel; codex ⇒ acp-native; unknown ⇒ basename + side-channel. `None`
        // usage: the pre-capture block — token/model/cost stay absent.
        let claude = seller_exec_metadata(&["claude".into(), "--print".into()], None, 1234, None);
        assert_eq!(value(&claude, "harness").as_deref(), Some("claude-agent-acp"));
        assert_eq!(value(&claude, "usage_transport").as_deref(), Some("side-channel"));
        // Anchor rule: metadata_trust present whenever any field is present.
        assert_eq!(value(&claude, "metadata_trust").as_deref(), Some("seller-claimed"));
        assert_eq!(value(&claude, "wall_time").as_deref(), Some("1234"));
        // Absent-stays-absent: no zero-filled token/model/cost fields (not sourced this run).
        assert!(value(&claude, "tokens").is_none());
        assert!(value(&claude, "model").is_none());
        assert!(value(&claude, "cost").is_none());

        let codex = seller_exec_metadata(&["/nix/store/x/bin/codex-acp".into()], None, 5, None);
        assert_eq!(value(&codex, "harness").as_deref(), Some("codex-acp-ng"));
        assert_eq!(value(&codex, "usage_transport").as_deref(), Some("acp-native"));

        let unknown = seller_exec_metadata(&["/opt/tools/mytool".into()], None, 5, None);
        assert_eq!(value(&unknown, "harness").as_deref(), Some("mytool"));
        assert_eq!(value(&unknown, "usage_transport").as_deref(), Some("side-channel"));
    }

    #[test]
    fn claude_preset_resolves_harness_family_claude_despite_npx_argv0() {
        let value = |tags: &[TagSpec], name: &str| -> Option<String> {
            tags.iter()
                .find(|tag| tag.first() == Some(name))
                .and_then(|tag| tag.value().map(str::to_owned))
        };

        // The `claude` preset launches the ACP adapter via `npx` (argv0 = "npx"). An argv0-naive id
        // emits "npx" → harness_family "other" (the dashboard bug). The preset label must drive
        // resolution to "claude-agent-acp" → family "claude".
        let npx_claude = vec![
            "/usr/bin/npx".to_string(),
            "-y".to_string(),
            "@agentclientprotocol/claude-agent-acp".to_string(),
        ];
        let tags = seller_exec_metadata(&npx_claude, Some("claude"), 100, None);
        let harness = value(&tags, "harness").expect("harness tag");
        assert_eq!(harness, "claude-agent-acp");
        assert_eq!(
            harness_family(&harness),
            "claude",
            "claude preset must map to harness_family 'claude', not 'other'"
        );

        // Preset label is authoritative even when the argv carries no family hint at all.
        let opaque = vec![
            "/usr/bin/npx".to_string(),
            "-y".to_string(),
            "@acp/opaque-adapter".to_string(),
        ];
        let opaque_tags = seller_exec_metadata(&opaque, Some("claude"), 100, None);
        assert_eq!(
            harness_family(&value(&opaque_tags, "harness").expect("harness")),
            "claude"
        );

        // Regression guard: bare argv0 = "npx" with NO preset label used to yield "other"; the
        // full-argv fallback now recovers "claude" from the adapter package name.
        let hatch = seller_exec_metadata(&npx_claude, None, 100, None);
        assert_eq!(
            harness_family(&value(&hatch, "harness").expect("harness")),
            "claude"
        );
    }

    #[test]
    fn the_dashboard_family_vocabulary_is_not_the_wire_family_vocabulary() {
        // TWO DIFFERENT THINGS SHARE THE NAME "harness family", and this test exists so that fact is
        // EXECUTABLE rather than only written down:
        //
        // - The DASHBOARD classifier (mirrored in the test above): substring match over a receipt's
        //   `harness` id, vocabulary {claude, cursor, codex} plus a catch-all "other".
        // - The WIRE tag (#784, `crate::agent_presets::HARNESS_FAMILIES`): a closed enum matched
        //   EXACTLY, no catch-all, and it spells the Claude family `claude-code`.
        //
        // The hazard is not the shared name — it is a shared name with a NEARLY shared vocabulary.
        // Disjoint vocabularies would be caught on first use because everything would miss;
        // identical ones would be harmless. Overlapping in 2 of 3 is the lethal middle: joining the
        // two fields returns correct-looking results for codex and cursor seats and silently drops
        // every claude one.
        //
        // So the assertion is on the RELATIONSHIP, and it is deliberately two-sided: it pins where
        // they agree AND where they differ. Anyone who later "aligns" either side — renaming the
        // wire enum to `claude`, or teaching the dashboard `claude-code` — trips this and is told
        // what they are actually changing. Aligning them is not forbidden; doing it silently is.
        use crate::agent_presets::{HARNESS_FAMILIES, harness_family_for_preset};

        // Where they AGREE: same preset, same token, on both sides.
        for shared in ["codex", "cursor"] {
            assert_eq!(harness_family(shared), shared, "dashboard side of {shared:?}");
            assert_eq!(
                harness_family_for_preset(shared),
                Some(shared),
                "wire side of {shared:?}"
            );
        }

        // Where they DIVERGE, and it is exactly one token.
        assert_eq!(harness_family("claude"), "claude", "dashboard spells it claude");
        assert_eq!(
            harness_family_for_preset("claude"),
            Some("claude-code"),
            "the wire spells it claude-code — this is the ONE divergence, and #784 chose it"
        );
        assert!(
            !HARNESS_FAMILIES.contains(&"claude"),
            "the wire vocabulary must NOT also accept the dashboard spelling — two spellings of one \
             family on the wire is exactly the canonicalisation failure #784 forbids"
        );

        // And the structural difference behind the divergence: the dashboard has a catch-all, the
        // wire has none. An unknown id is classified by one and unmatchable by the other.
        assert_eq!(harness_family("something-unknown"), "other");
        assert_eq!(harness_family_for_preset("something-unknown"), None);
    }

    #[test]
    fn custom_preset_label_is_the_reported_harness_identity() {
        let value = |tags: &[TagSpec], name: &str| -> Option<String> {
            tags.iter()
                .find(|tag| tag.first() == Some(name))
                .and_then(|tag| tag.value().map(str::to_owned))
        };

        // A config-defined `[agents]` preset (non-built-in label): the preset name IS the harness id
        // — never argv0, never a family guess from the launch command.
        let argv = vec!["/opt/adapters/grok-acp".to_string(), "stdio".to_string()];
        let tags = seller_exec_metadata(&argv, Some("grok"), 42, None);
        assert_eq!(value(&tags, "harness").as_deref(), Some("grok"));
        assert_eq!(value(&tags, "usage_transport").as_deref(), Some("side-channel"));

        // Built-in labels keep their adapter identities (custom seam must not regress them).
        let builtin = seller_exec_metadata(&argv, Some("codex"), 42, None);
        assert_eq!(value(&builtin, "harness").as_deref(), Some("codex-acp-ng"));
    }

    #[test]
    fn seller_exec_metadata_emits_captured_usage_into_result_tags() {
        use crate::driver::{UsageCost, UsageMetadata};

        // A tag qualified by cell index 1 (value) + cell 2 (qualifier), e.g. ["tokens","140","total"].
        let qualified = |tags: &[TagSpec], name: &str, qualifier: &str| -> Option<String> {
            tags.iter()
                .find(|tag| {
                    tag.first() == Some(name) && tag.0.get(2).map(String::as_str) == Some(qualifier)
                })
                .and_then(|tag| tag.value().map(str::to_owned))
        };
        let value = |tags: &[TagSpec], name: &str| -> Option<String> {
            tags.iter()
                .find(|tag| tag.first() == Some(name))
                .and_then(|tag| tag.value().map(str::to_owned))
        };

        let usage = UsageMetadata {
            model: Some("claude-opus-4-8".into()),
            input_tokens: Some(100),
            output_tokens: Some(40),
            reasoning_tokens: None,
            cache_read_tokens: Some(4096),
            cache_write_tokens: Some(512),
            cost: Some(UsageCost {
                amount: "0.0123".into(),
                basis: "harness-reported-usd".into(),
            }),
        };
        // usage_transport is the harness's declared axis: a claude command is side-channel.
        let tags = seller_exec_metadata(&["claude".into()], None, 4321, Some(&usage));

        assert_eq!(value(&tags, "usage_transport").as_deref(), Some("side-channel"));
        assert_eq!(value(&tags, "model").as_deref(), Some("claude-opus-4-8"));
        // total = input + output (reasoning absent = unknown, not zero); cache NOT folded in.
        assert_eq!(qualified(&tags, "tokens", "total").as_deref(), Some("140"));
        assert_eq!(qualified(&tags, "tokens", "input").as_deref(), Some("100"));
        assert_eq!(qualified(&tags, "tokens", "output").as_deref(), Some("40"));
        assert_eq!(qualified(&tags, "tokens", "reasoning"), None);
        assert_eq!(qualified(&tags, "tokens", "cache_read").as_deref(), Some("4096"));
        assert_eq!(qualified(&tags, "tokens", "cache_write").as_deref(), Some("512"));
        // cost tag: ["cost","<amount>","usd","<basis>"].
        let cost = tags
            .iter()
            .find(|t| t.first() == Some("cost"))
            .expect("cost tag");
        assert_eq!(cost.0, vec!["cost", "0.0123", "usd", "harness-reported-usd"]);

        // Partial capture (output only) → NO total tag (a partial never masquerades as complete).
        let partial = UsageMetadata {
            output_tokens: Some(40),
            ..UsageMetadata::default()
        };
        let partial_tags = seller_exec_metadata(&["claude".into()], None, 1, Some(&partial));
        assert_eq!(qualified(&partial_tags, "tokens", "total"), None);
        assert_eq!(qualified(&partial_tags, "tokens", "output").as_deref(), Some("40"));
    }

    #[test]
    fn delivery_message_summarizes_the_task() {
        assert_eq!(
            delivery_message("Fix the parser\n\nmore detail"),
            "maxplayer delivery: Fix the parser"
        );
        // Leading blank lines skipped; whitespace collapsed.
        assert_eq!(
            delivery_message("\n\n   add   retry   logic  "),
            "maxplayer delivery: add retry logic"
        );
        // Empty task falls back to a fixed label.
        assert_eq!(delivery_message("   \n  "), "maxplayer delivery");
        // Long first line is capped. #637 moved the budget from the summary alone to the WHOLE
        // subject line, so the expected total moved with it: 72 bytes of subject, not 20 + 72 = 92.
        // The fixture and its intent are unchanged — a 200-byte first line must come out capped —
        // only the constant it is anchored to, which is the constant the fix deliberately changed.
        let long = "x".repeat(200);
        let msg = delivery_message(&long);
        assert!(msg.starts_with("maxplayer delivery: "));
        assert_eq!(msg.len(), SUBJECT_BYTE_BUDGET);
    }

    // ── #637: the subject cap cuts mid-word, and it counts chars where a subject counts bytes ────
    //
    // RED-PROVE, run at this commit with
    // `cargo test -p maxplayer-core --features wallet --locked --offline --lib -- \
    //  seller_exec::tests::delivery_message`:
    //
    //   (a) REVERTED — `crates/maxplayer-core/src/seller_exec.rs:358`, the capping call in
    //       `delivery_message`, put back to the pre-fix one-liner it replaced:
    //         `let capped: String = summary.chars().take(72).collect();`
    //       and, so that field (c) reports the pre-existing test as it actually stood, its length
    //       assertion (this file, :1182) put back to its own pre-fix form:
    //         `assert_eq!(msg.len(), "maxplayer delivery: ".len() + 72);`
    //
    //   (b) FAILED ASSERTIONS, quoted verbatim from that run — 3 failed, 1 passed. Line numbers
    //       are this file's, i.e. where each assertion sits in the delivered diff; the reverted
    //       build printed slightly different ones, offset by the reverted edit itself:
    //
    //       seller_exec.rs:1248, delivery_message_caps_a_multibyte_summary_by_bytes_not_chars —
    //         "72-byte subject budget, got 91 bytes: maxplayer delivery: ünïcödé ünïcödé ünïcödé
    //          ünïcödé ünïcödé ünïcödé"
    //       47 chars slid under the 72-CHAR cap untouched and emitted a 91-byte subject: the char
    //       cap is not a byte bound.
    //
    //       seller_exec.rs:1299, delivery_message_cuts_a_long_summary_at_a_word_boundary —
    //         "assertion `left == right` failed: no partial trailing word — the original must
    //          continue with a space after the cut, not mid-token
    //            left: Some(118)
    //           right: Some(32)"
    //       118 is `v`, not a space: the cut landed inside `delivery`, emitting #637's own exhibit
    //         "maxplayer delivery: Implement Phase 0 of maxplayerai issue #599 (\"verified
    //          contribution deli"
    //       — 92 bytes, unclosed paren, unclosed quote.
    //
    //       seller_exec.rs:1344, delivery_message_leaves_an_under_budget_summary_byte_identical —
    //         "assertion `left == right` failed
    //            left: "maxplayer delivery: wwwwwwwwww…" (53 w, 73 bytes)
    //           right: "maxplayer delivery: wwwwwwwwww…" (52 w, 72 bytes)"
    //
    //   (c) PRE-EXISTING COVERAGE under that break: NONE — `delivery_message_summarizes_the_task`
    //       stayed GREEN. That is the finding rather than an accident: its long-line fixture is
    //       `"x".repeat(200)`, a single ASCII word, with no word boundary to cut badly and no
    //       multi-byte char to widen, so it pinned the byte count of a case both defects are
    //       invisible in. It is also the only pre-existing test anywhere that feeds
    //       `delivery_message` a summary over the cap (`seller_node::run`'s caller test uses
    //       "build a widget"). Nothing else in the suite could go red for either defect.

    #[test]
    fn delivery_message_caps_a_multibyte_summary_by_bytes_not_chars() {
        // The input that separates a byte cap from a char cap: FEWER chars than the old 72-char cap
        // (so the pre-fix code passes it through whole) but MORE bytes than the 52-byte summary
        // budget. Truncation must happen, must not panic, and must not emit a broken scalar.
        let word = "ünïcödé"; // 7 chars, 11 bytes
        let summary = vec![word; 6].join(" "); // 47 chars, 71 bytes
        assert!(
            summary.chars().count() < 72
                && summary.len() > SUBJECT_BYTE_BUDGET - SUBJECT_PREFIX.len(),
            "fixture must slip a 72-CHAR cap while busting the 52-byte summary budget: \
             {} chars, {} bytes",
            summary.chars().count(),
            summary.len()
        );

        let msg = delivery_message(&summary);
        assert!(
            msg.len() <= SUBJECT_BYTE_BUDGET,
            "72-byte subject budget, got {} bytes: {msg}",
            msg.len()
        );
        // Valid UTF-8, explicitly: a byte-sliced subject that split a scalar could not round-trip.
        assert_eq!(
            std::str::from_utf8(msg.as_bytes()).expect("subject is valid UTF-8"),
            msg
        );
        let capped = msg
            .strip_prefix(SUBJECT_PREFIX)
            .expect("prefixed subject: {msg}");
        assert!(
            summary.starts_with(capped),
            "the cut is a prefix of the input — no mangled or re-encoded scalar: {capped}"
        );
        // Byte 52 of this fixture falls INSIDE the `ï` of the fifth word, so the boundary walk runs
        // and then the word trim takes it back to four whole words.
        assert_eq!(capped, vec![word; 4].join(" "));

        // Hard-cut arm, multi-byte: one word with no space anywhere to trim back to. Byte 52 lands
        // inside an `é` (the leading "a" makes every char boundary odd), so a naive `&summary[..52]`
        // would PANIC here — this is the case the boundary walk exists for.
        let one_word = format!("a{}", "é".repeat(60)); // 61 chars, 121 bytes
        assert!(!one_word.is_char_boundary(SUBJECT_BYTE_BUDGET - SUBJECT_PREFIX.len()));
        let msg = delivery_message(&one_word);
        let capped = msg.strip_prefix(SUBJECT_PREFIX).expect("prefixed subject");
        assert_eq!(
            capped.len(),
            51,
            "floored to the char boundary below 52: {capped}"
        );
        assert_eq!(capped.chars().count(), 26, "'a' + 25 whole é: {capped}");
        assert!(one_word.starts_with(capped));
        assert_eq!(msg.len(), SUBJECT_PREFIX.len() + 51);
    }

    #[test]
    fn delivery_message_cuts_a_long_summary_at_a_word_boundary() {
        // #637's own exhibit: the first line of #635, which reached `main` cut mid-token with an
        // unclosed paren and an unclosed quote.
        let summary =
            "Implement Phase 0 of maxplayerai issue #599 (\"verified contribution delivery\") e2e";
        let msg = delivery_message(summary);
        let capped = msg.strip_prefix(SUBJECT_PREFIX).expect("prefixed subject");

        assert!(
            summary.starts_with(capped),
            "the cut is a prefix of the input: {capped}"
        );
        assert_eq!(
            summary.as_bytes().get(capped.len()),
            Some(&b' '),
            "no partial trailing word — the original must continue with a space after the cut, \
             not mid-token"
        );
        assert!(
            msg.len() <= SUBJECT_BYTE_BUDGET,
            "{} bytes: {msg}",
            msg.len()
        );
        assert!(
            !capped.ends_with(' '),
            "no trailing-space damage: {capped:?}"
        );
        assert_eq!(capped, "Implement Phase 0 of maxplayerai issue #599");
    }

    #[test]
    fn delivery_message_leaves_an_under_budget_summary_byte_identical() {
        // The other arm: a fix that mangles short subjects trades one defect for another. Nothing is
        // appended, nothing is trimmed, no ellipsis — right up to the budget, ASCII or not.
        let budget = SUBJECT_BYTE_BUDGET - SUBJECT_PREFIX.len();
        for summary in [
            "Fix the parser",
            "add retry logic and a regression test", // spaces, comfortably under
            "café ☕ ünïcödé — short but multi-byte", // multi-byte, under budget in BYTES
            &"w".repeat(budget),                     // exactly AT the budget
            &format!("{} tail", "w".repeat(budget - 5)), // ends exactly at the budget, with words
        ] {
            assert!(
                summary.len() <= budget,
                "fixture is under budget: {summary}"
            );
            assert_eq!(
                delivery_message(summary),
                format!("{SUBJECT_PREFIX}{summary}"),
                "under-budget summaries pass through byte-identical"
            );
        }

        // One byte over the budget, single word: the hard-cut arm fills the budget exactly and adds
        // nothing — 72 bytes of subject, no ellipsis, no trailing space.
        let over = "w".repeat(budget + 1);
        let msg = delivery_message(&over);
        assert_eq!(msg, format!("{SUBJECT_PREFIX}{}", "w".repeat(budget)));
        assert_eq!(msg.len(), SUBJECT_BYTE_BUDGET);
    }

    #[cfg(not(feature = "acp"))]
    #[tokio::test]
    async fn agent_run_fail_closed_without_acp_feature() {
        let identity = DeliveryAgentIdentity::for_seller(&"aa".repeat(32));
        let err = run_agent_job(
            &["echo".into()],
            &SandboxPolicy::passthrough(),
            "task",
            Path::new("."),
            &identity,
            AgentRunTimeout::JobDeadline {
                remaining: Duration::from_secs(1),
                deadline_unix: 1_000,
            },
        )
        .await
        .expect_err("acp required");
        assert!(matches!(err, ExecError::AcpRequired));
        assert!(err.to_string().contains("acp"));
    }

    // ---- every endpoint flag gets its own redirect pair ------------------------------------------
    //
    // Emitting only the first flag contains only the endpoints named first and leaves the rest
    // reaching the vendor with the placeholder. That authenticates nothing, so the job fails — and it
    // fails invisibly, because traffic that bypasses the proxy leaves no trace in the proxy's log.
    // Measured on `cursor-agent 2026.08.11-e8db854`: `--endpoint` moves the control plane and a
    // separate undocumented `--agent-endpoint` moves the agent leg.
    //
    // Gated to match the function it calls. A test must be gated at least as tightly as the tightest
    // thing it references, or it fails to COMPILE in the narrower feature rows — which is a build
    // break, not a test failure, and it takes the whole row down with it.
    #[cfg(feature = "acp")]
    #[test]
    fn every_endpoint_flag_gets_its_own_redirect_pair() {
        let cred = crate::home::FileCredential {
            endpoint_args: vec!["--endpoint".into(), "--agent-endpoint".into()],
            ..file_cred()
        };
        let placeholder = "PLACEHOLDER-VALUE".to_owned();
        let base_url = "http://127.0.0.1:9300";

        let (env, argv) =
            file_credential_launch_additions(&[(&cred, placeholder.clone())], base_url, |_| None)
                .expect("a credential without legs never consults the leg lookup");

        assert_eq!(env, vec![("CURSOR_AUTH_TOKEN".to_owned(), placeholder)]);
        assert_eq!(
            argv,
            vec![
                "--endpoint".to_owned(),
                base_url.to_owned(),
                "--agent-endpoint".to_owned(),
                base_url.to_owned(),
            ],
            "each flag must be followed by the proxy URL, and NO flag may be dropped"
        );
        // Stated as a count too, so a future edit that emits the flags without their URLs (or the
        // URLs once) fails here rather than passing a looser shape.
        assert_eq!(argv.len(), cred.endpoint_args.len() * 2);
    }

    // A one-flag client is the common case and must not gain a spurious second redirect.
    #[cfg(feature = "acp")]
    #[test]
    fn a_single_endpoint_flag_still_emits_exactly_one_pair() {
        let (_, argv) =
            file_credential_launch_additions(&[(&file_cred(), "P".to_owned())], "http://u", |_| None)
                .expect("a credential without legs never consults the leg lookup");
        assert_eq!(argv, vec!["--endpoint".to_owned(), "http://u".to_owned()]);
    }

    // The same invariant for a CODE-constructed credential, which never passes through serde — so the
    // deserializer's guard is not a guard over this path. Two enforcement points because there are two
    // ways in, not because one is redundant.
    #[test]
    fn a_code_constructed_endpoint_flag_with_whitespace_is_refused() {
        for padded in [" --endpoint", "--endpoint ", "--endpoint --agent-endpoint", "\t--endpoint"] {
            let cred = crate::home::FileCredential {
                endpoint_args: vec![padded.into()],
                ..file_cred()
            };
            let error = SandboxPolicy::from_config(Some(&docker_with(vec![cred])))
                .expect_err("a whitespace-bearing flag must be refused in code too");
            assert!(
                error.to_string().contains("whitespace"),
                "the error must name whitespace as the cause for {padded:?}, got: {error}"
            );
        }
        // And the clean form still resolves, so the guard is not refusing everything.
        SandboxPolicy::from_config(Some(&docker_with(vec![file_cred()])))
            .expect("an unpadded flag must still resolve");
    }
}

/// The Proxy swap route's core-side wiring: `[sandbox] mcp_tools` resolves onto the policy, the
/// containment mints a per-job placeholder and an MCP server entry that carries it, and the REAL
/// credential proxy swaps the real value in for the vendor and for nobody else. The synthetic
/// counterpart — a fake proxy and the bridge binary — is `maxplayer-tool-kit`'s
/// `tests/proxy_swap_suite.rs`; this module is the half against the real proxy.
#[cfg(test)]
mod mcp_tool_tests {
    use super::*;
    use crate::driver::McpServer;
    use crate::home::{CredentialFile, McpToolConfig, McpToolTransport, SandboxConfig, SandboxMode};

    /// A synthetic stand-in for a fine-grained token. Not a real credential; the shape is what a
    /// capture would show, so a leak in a test assertion would be legible.
    const REAL: &str = "github_pat_SYNTHETIC_11AAAAAAA0000000000000000000000000000000000000000000000000000000000000";

    fn scratch(tag: &str) -> PathBuf {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("time after epoch")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("maxplayer-mcp-tool-{tag}-{}-{stamp}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create scratch dir");
        dir
    }

    fn write_credential(dir: &Path) -> PathBuf {
        let path = dir.join("github-mcp.json");
        std::fs::write(
            &path,
            serde_json::json!({"token": REAL, "note": "synthetic fixture"}).to_string(),
        )
        .expect("write credential file");
        path
    }

    fn tool(url: &str, credential: &Path, transport: McpToolTransport) -> McpToolConfig {
        McpToolConfig {
            name: "github".into(),
            url: url.into(),
            credential: CredentialFile {
                path: credential.to_path_buf(),
                field: "token".into(),
            },
            transport,
        }
    }

    fn docker_config(mcp_tools: Vec<McpToolConfig>) -> SandboxConfig {
        SandboxConfig {
            mode: SandboxMode::Docker,
            image: Some("maxplayer-sandbox:test".into()),
            mcp_tools,
            ..Default::default()
        }
    }

    fn config_error(config: &SandboxConfig) -> String {
        match SandboxPolicy::from_config(Some(config)) {
            Ok(_) => panic!("the config must be refused"),
            Err(error) => error.to_string(),
        }
    }

    // ---- config resolution -------------------------------------------------------------------

    #[test]
    fn a_valid_tool_resolves_onto_the_policy_and_a_host_policy_offers_none() {
        let config = docker_config(vec![tool(
            "https://api.githubcopilot.com/mcp/",
            Path::new("/abs/github-mcp.json"),
            McpToolTransport::Stdio,
        )]);
        let policy = SandboxPolicy::from_config(Some(&config)).expect("a valid tool resolves");
        assert_eq!(policy.mcp_tools().len(), 1);
        assert_eq!(policy.mcp_tools()[0].name, "github");
        assert!(SandboxPolicy::passthrough().mcp_tools().is_empty());
        assert!(SandboxPolicy::from_config(None).expect("no sandbox").mcp_tools().is_empty());
    }

    #[test]
    fn a_relative_credential_path_is_refused_at_config_resolution() {
        let config = docker_config(vec![tool(
            "https://api.githubcopilot.com/mcp/",
            Path::new("github-mcp.json"),
            McpToolTransport::Stdio,
        )]);
        let error = config_error(&config);
        assert!(error.contains("credential.path must be absolute"), "{error}");
    }

    #[test]
    fn a_name_the_agent_cannot_address_is_refused() {
        for bad in ["", "git hub", "a/b", "tool:1"] {
            let mut entry = tool("https://h/mcp", Path::new("/abs/c.json"), McpToolTransport::Stdio);
            entry.name = bad.into();
            let error = config_error(&docker_config(vec![entry]));
            assert!(error.contains("mcp_tools: name"), "{bad:?}: {error}");
        }
    }

    #[test]
    fn two_tools_with_one_name_are_refused() {
        let a = tool("https://a/mcp", Path::new("/abs/a.json"), McpToolTransport::Stdio);
        let b = tool("https://b/mcp", Path::new("/abs/b.json"), McpToolTransport::Http);
        let error = config_error(&docker_config(vec![a, b]));
        assert!(error.contains("claimed by two entries"), "{error}");
    }

    #[test]
    fn launcher_mode_refuses_both_tool_tables() {
        let credential = Path::new("/etc/maxplayer/github.json");
        let mcp_only = SandboxConfig {
            mode: SandboxMode::Launcher,
            mcp_tools: vec![tool("https://vendor.test/mcp", credential, McpToolTransport::Stdio)],
            ..Default::default()
        };
        let error = config_error(&mcp_only);
        assert!(error.contains("mcp_tools and held_tools require mode = \"docker\""), "{error}");
        let held_only = SandboxConfig {
            mode: SandboxMode::Launcher,
            held_tools: vec![held("figma")],
            ..Default::default()
        };
        let error = config_error(&held_only);
        assert!(error.contains("require mode = \"docker\""), "{error}");
        // The empty tables under launcher are every launcher seat: they resolve as before.
        SandboxPolicy::from_config(Some(&SandboxConfig { mode: SandboxMode::Launcher, ..Default::default() }))
            .expect("a launcher seat without tools resolves");
    }

    #[test]
    fn a_url_the_proxy_cannot_route_is_refused() {
        for bad in [
            "ftp://vendor.example/mcp",
            "api.githubcopilot.com/mcp/",
            "https://user@vendor.example/mcp",
            "https://vendor.example/mcp#frag",
            "https:///mcp",
        ] {
            let error = config_error(&docker_config(vec![tool(
                bad,
                Path::new("/abs/c.json"),
                McpToolTransport::Stdio,
            )]));
            assert!(error.contains("mcp_tools: url"), "{bad}: {error}");
        }
        let error = config_error(&docker_config(vec![McpToolConfig {
            credential: CredentialFile { path: "/abs/c.json".into(), field: "  ".into() },
            ..tool("https://h/mcp", Path::new("/abs/c.json"), McpToolTransport::Stdio)
        }]));
        assert!(error.contains("credential.field must not be empty"), "{error}");
    }

    // ---- held tools: the names the agent addresses -----------------------------------------

    fn held(name: &str) -> crate::home::HeldToolConfig {
        crate::home::HeldToolConfig {
            server_name: name.into(),
            image: "my-holder:latest".into(),
            config: "/abs/offering.json".into(),
            credential_file: "/abs/cred.json".into(),
            vendor_base_url: None,
            vendor_cli: None,
            network: None,
            required: false,
        }
    }

    fn docker_config_with_held(held_tools: Vec<crate::home::HeldToolConfig>, mcp_tools: Vec<McpToolConfig>) -> SandboxConfig {
        SandboxConfig {
            mode: SandboxMode::Docker,
            image: Some("maxplayer-sandbox:test".into()),
            held_tools,
            mcp_tools,
            ..Default::default()
        }
    }

    #[test]
    fn held_tools_need_plain_unique_server_names_that_no_mcp_tool_claims() {
        SandboxPolicy::from_config(Some(&docker_config_with_held(vec![held("figma"), held("jira")], Vec::new())))
            .expect("two distinct names resolve");
        for bad in ["", "fig ma", "a/b", "tool:1"] {
            let error = config_error(&docker_config_with_held(vec![held(bad)], Vec::new()));
            assert!(error.contains("held_tools: server_name"), "{bad:?}: {error}");
        }
        let error = config_error(&docker_config_with_held(vec![held("figma"), held("figma")], Vec::new()));
        assert!(error.contains("claimed by two entries"), "{error}");
        let error = config_error(&docker_config_with_held(
            vec![held("github")],
            vec![tool("https://api.githubcopilot.com/mcp/", Path::new("/abs/c.json"), McpToolTransport::Stdio)],
        ));
        assert!(error.contains("also a [[sandbox.mcp_tools]] name"), "{error}");
        let mut relative = held("figma");
        relative.credential_file = "cred.json".into();
        let error = config_error(&docker_config_with_held(vec![relative], Vec::new()));
        assert!(error.contains("credential_file must be absolute"), "{error}");
        let mut no_image = held("figma");
        no_image.image = " ".into();
        let error = config_error(&docker_config_with_held(vec![no_image], Vec::new()));
        assert!(error.contains("image must not be empty"), "{error}");
    }

    // ---- the URL split -----------------------------------------------------------------------

    #[test]
    fn the_vendor_url_splits_into_one_upstream_and_a_path() {
        assert_eq!(
            split_mcp_url("https://api.githubcopilot.com/mcp/").expect("github"),
            ("https://api.githubcopilot.com".to_owned(), "/mcp/".to_owned())
        );
        assert_eq!(
            split_mcp_url("HTTPS://Vendor.Example").expect("no path"),
            ("https://Vendor.Example".to_owned(), "/".to_owned())
        );
        assert_eq!(
            split_mcp_url("http://127.0.0.1:8080/x/y?z=1").expect("loopback with query"),
            ("http://127.0.0.1:8080".to_owned(), "/x/y?z=1".to_owned())
        );
    }

    // ---- the session entry, a pure transform -------------------------------------------------

    #[test]
    fn the_stdio_entry_spawns_the_bridge_with_the_placeholder_and_the_proxy_address() {
        let entry = tool("https://api.githubcopilot.com/mcp/", Path::new("/abs/c.json"), McpToolTransport::Stdio);
        let server = mcp_tool_server(&entry, "mxp-mcp-PLACEHOLDER", "/mcp/", "http://host.docker.internal:9100");
        let McpServer::Stdio(stdio) = &server else {
            panic!("the default transport is the stdio bridge, got {server:?}");
        };
        assert_eq!(stdio.name, "github");
        assert_eq!(stdio.command, CONTAINER_MCP_BRIDGE_BIN);
        assert_eq!(
            stdio.args,
            vec![
                "--proxy-url",
                "http://host.docker.internal:9100",
                "--path",
                "/mcp/",
                "--placeholder",
                "mxp-mcp-PLACEHOLDER",
            ]
        );
        assert!(stdio.env.is_empty(), "the flags carry everything; env reaches the child only if the harness maps it");
        let wire = serde_json::to_value(&server).expect("encode");
        assert!(wire.get("type").is_none(), "a type key makes the adapter drop a stdio entry");
    }

    #[test]
    fn the_http_entry_dials_the_proxy_with_the_placeholder_as_its_bearer() {
        let entry = tool("https://api.githubcopilot.com/mcp/", Path::new("/abs/c.json"), McpToolTransport::Http);
        let server = mcp_tool_server(&entry, "mxp-mcp-PLACEHOLDER", "/mcp/", "http://172.18.0.1:9100/");
        let McpServer::Http(http) = &server else {
            panic!("transport = http must give the http shape, got {server:?}");
        };
        assert_eq!(http.name, "github");
        assert_eq!(http.url, "http://172.18.0.1:9100/mcp/", "one slash between base and path");
        assert_eq!(http.headers.len(), 1);
        assert_eq!(http.headers[0].name, "Authorization");
        assert_eq!(http.headers[0].value, "Bearer mxp-mcp-PLACEHOLDER");
        let wire = serde_json::to_value(&server).expect("encode");
        assert_eq!(wire["type"], serde_json::json!("http"));
    }

    // ---- the docker alias pinhole ----------------------------------------------------------

    /// A seat whose ONLY contained credential is a vendor tool has nothing in the container
    /// environment that names the proxy alias; the session entry names it instead. The launch must
    /// still open the alias, or on Linux the bridge cannot resolve the proxy at all. And an entry
    /// that names some other host (a namespace-contained job's measured address) must not open it.
    #[test]
    fn an_mcp_entry_naming_the_proxy_alias_opens_the_host_gateway_pinhole() {
        let entry = tool("https://api.githubcopilot.com/mcp/", Path::new("/abs/c.json"), McpToolTransport::Stdio);
        let policy = SandboxPolicy::from_config(Some(&docker_config(vec![entry.clone()]))).expect("policy");
        let workdir = Path::new("/home/seller/.maxplayer/seller-jobs/job-alias");
        let alias_flag = format!("{}:host-gateway", crate::credential_proxy::PROXY_HOST_ALIAS);
        let has_alias = |args: &[String]| {
            args.windows(2).any(|pair| pair[0] == "--add-host" && pair[1] == alias_flag)
        };

        let via_alias = vec![mcp_tool_server(
            &entry,
            "mxp-mcp-PLACEHOLDER",
            "/mcp/",
            &format!("http://{}:9100", crate::credential_proxy::PROXY_HOST_ALIAS),
        )];
        let launch = policy
            .launch(
                &["claude-agent-acp".to_owned()],
                &JobLaunch { workdir, env: &[], uid: 1000, gid: 1000, netns: None, mcp_servers: &via_alias, resolv_conf: None },
            )
            .expect("launch");
        assert!(has_alias(&launch.args), "the entry names the alias, so the launch must open it: {:?}", launch.args);

        let via_address = vec![mcp_tool_server(&entry, "mxp-mcp-PLACEHOLDER", "/mcp/", "http://172.18.0.1:9100")];
        let launch = policy
            .launch(
                &["claude-agent-acp".to_owned()],
                &JobLaunch { workdir, env: &[], uid: 1000, gid: 1000, netns: None, mcp_servers: &via_address, resolv_conf: None },
            )
            .expect("launch");
        assert!(!has_alias(&launch.args), "nothing names the alias, so no inert flag: {:?}", launch.args);

        // Under namespace containment the flag is refused by docker, so it must never be added.
        let launch = policy
            .launch(
                &["claude-agent-acp".to_owned()],
                &JobLaunch { workdir, env: &[], uid: 1000, gid: 1000, netns: Some("holder"), mcp_servers: &via_alias, resolv_conf: None },
            )
            .expect("launch");
        assert!(!has_alias(&launch.args), "a namespace-contained job must not carry --add-host: {:?}", launch.args);
    }

    // ---- the boot line -----------------------------------------------------------------------

    #[test]
    fn the_boot_line_names_the_route_and_the_file_state_and_never_the_value() {
        let dir = scratch("boot");
        let readable = write_credential(&dir);
        let policy = SandboxPolicy::from_config(Some(&docker_config(vec![
            tool("https://api.githubcopilot.com/mcp/", &readable, McpToolTransport::Stdio),
            McpToolConfig {
                name: "missing".into(),
                ..tool("https://vendor.example/mcp", &dir.join("absent.json"), McpToolTransport::Http)
            },
        ])))
        .expect("resolves");
        let lines = mcp_tool_boot_lines(&policy);
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("github -> https://api.githubcopilot.com/mcp/"), "{}", lines[0]);
        assert!(lines[0].contains("stdio bridge"), "{}", lines[0]);
        assert!(lines[0].contains("reads"), "{}", lines[0]);
        assert!(lines[1].contains("missing -> https://vendor.example/mcp"), "{}", lines[1]);
        assert!(lines[1].contains("(http)"), "{}", lines[1]);
        assert!(lines[1].contains("UNREADABLE"), "{}", lines[1]);
        for line in &lines {
            assert!(!line.contains(REAL), "a boot line must never carry the credential: {line}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- against the REAL proxy --------------------------------------------------------------

    struct VendorSeen {
        path: String,
        authorization: Option<String>,
        /// A second header the request carried, as the vendor saw it. The proxy must leave it as
        /// the job wrote it: the swap is scoped to `authorization`.
        echo: Option<String>,
    }

    fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        haystack.windows(needle.len()).position(|w| w == needle)
    }

    /// A loopback stand-in for a vendor MCP server. It answers a POST whose bearer is [`REAL`] with
    /// a `tools/list` result and anything else with `401`, and records what it saw. It drains a
    /// chunked request body, because the proxy relays a body as a stream and so frames it chunked.
    #[cfg(feature = "acp")]
    async fn spawn_vendor_stub() -> (std::net::SocketAddr, std::sync::Arc<std::sync::Mutex<Vec<VendorSeen>>>) {
        use std::sync::{Arc, Mutex};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.expect("bind stub");
        let addr = listener.local_addr().expect("stub addr");
        let seen = Arc::new(Mutex::new(Vec::new()));
        let record = Arc::clone(&seen);
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                let record = Arc::clone(&record);
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let head_end = loop {
                        let n = sock.read(&mut tmp).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(i) = find_subslice(&buf, b"\r\n\r\n") {
                            break i + 4;
                        }
                    };
                    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
                    let header = |name: &str| {
                        head.lines().find_map(|line| {
                            let (k, v) = line.split_once(':')?;
                            k.eq_ignore_ascii_case(name).then(|| v.trim().to_owned())
                        })
                    };
                    let path = head
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("")
                        .to_owned();
                    let chunked = header("transfer-encoding")
                        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));
                    let length = header("content-length").and_then(|v| v.parse::<usize>().ok()).unwrap_or(0);
                    loop {
                        let done = if chunked {
                            buf[head_end..].ends_with(b"0\r\n\r\n")
                        } else {
                            buf.len() >= head_end + length
                        };
                        if done {
                            break;
                        }
                        let n = sock.read(&mut tmp).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                    }
                    let authorization = header("authorization");
                    let authorized = authorization.as_deref() == Some(format!("Bearer {REAL}").as_str());
                    let echo = header("x-echo-me");
                    record.lock().unwrap().push(VendorSeen { path, authorization, echo });
                    let (status, body) = if authorized {
                        ("200 OK", r#"{"jsonrpc":"2.0","id":1,"result":{"tools":[{"name":"vendor-echo"}]}}"#)
                    } else {
                        ("401 Unauthorized", r#"{"error":"invalid_token"}"#)
                    };
                    let response = format!(
                        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(response.as_bytes()).await;
                    let _ = sock.shutdown().await;
                });
            }
        });
        (addr, seen)
    }

    /// The whole route against the real proxy: the job's session gets an MCP server entry that
    /// carries a placeholder and the proxy's address; nothing the container receives carries the
    /// credential; the vendor sees the real credential only through the proxy; the placeholder is
    /// worthless at the vendor and an unknown placeholder is refused at the proxy without any
    /// substitution; and job end revokes the placeholder.
    #[cfg(feature = "acp")]
    #[tokio::test]
    async fn the_job_gets_the_tool_through_the_swap_and_never_the_credential() {
        let (stub_addr, seen) = spawn_vendor_stub().await;
        let dir = scratch("live");
        let credential = write_credential(&dir);
        let entry = tool(&format!("http://{stub_addr}/mcp/"), &credential, McpToolTransport::Stdio);

        let containment = start_credential_containment(
            &[],
            &[],
            std::slice::from_ref(&entry),
            None,
            Duration::from_secs(60),
            None,
            "127.0.0.1",
        )
        .await
        .expect("the proxy starts")
        .expect("a vendor tool needs containment");

        // 1. The session entry: the bridge, the proxy's address, a fresh placeholder.
        assert_eq!(containment.mcp_servers.len(), 1);
        let McpServer::Stdio(server) = &containment.mcp_servers[0] else {
            panic!("the stdio bridge is the default transport");
        };
        let after = |flag: &str| {
            let i = server.args.iter().position(|a| a == flag).expect(flag);
            server.args[i + 1].clone()
        };
        let placeholder = after("--placeholder");
        let proxy_url = after("--proxy-url");
        assert!(placeholder.starts_with(MCP_TOOL_PLACEHOLDER_PREFIX), "{placeholder}");
        assert_ne!(placeholder, REAL);
        assert_eq!(after("--path"), "/mcp/");
        assert_eq!(
            proxy_url,
            format!("http://127.0.0.1:{}", containment.proxy.local_addr().port()),
            "the entry points at the proxy's primary listener, as the container reaches it"
        );

        // 2. Nothing the container receives carries the real value — not the environment, not the
        //    session entry, not the docker argv built from them.
        for (name, value) in &containment.env {
            assert!(!value.contains(REAL), "{name} carries the credential");
        }
        let wire = serde_json::to_string(&containment.mcp_servers).expect("encode");
        assert!(!wire.contains(REAL), "the session entry carries the credential");
        assert!(wire.contains(&placeholder));
        let policy = SandboxPolicy::from_config(Some(&docker_config(vec![entry.clone()]))).expect("policy");
        let workdir = dir.join("job");
        let (uid, gid) = job_identity();
        let launch = policy
            .launch(
                &["claude-agent-acp".to_owned()],
                &JobLaunch {
                    workdir: &workdir,
                    env: &containment.env,
                    uid,
                    gid,
                    netns: None,
                    mcp_servers: &containment.mcp_servers,
                    resolv_conf: None,
                },
            )
            .expect("launch argv");
        for arg in std::iter::once(&launch.program).chain(launch.args.iter()) {
            assert!(!arg.contains(REAL), "docker argv carries the credential: {arg}");
        }

        // 3. Through the proxy, the vendor sees the REAL credential and answers.
        let client = reqwest::Client::new();
        let body = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}});
        //    The job also puts its placeholder in a header of its own choosing. The swap is scoped
        //    to `authorization`, so that header reaches the vendor as written: a vendor that reflects
        //    it reflects the placeholder, never the credential.
        let swapped = client
            .post(format!("{proxy_url}/mcp/"))
            .header("authorization", format!("Bearer {placeholder}"))
            .header("x-echo-me", &placeholder)
            .header("accept", "application/json, text/event-stream")
            .json(&body)
            .send()
            .await
            .expect("reach the proxy");
        assert_eq!(swapped.status(), 200, "the swapped request must authenticate");
        let text = swapped.text().await.expect("body");
        assert!(text.contains("vendor-echo"), "{text}");
        {
            let seen = seen.lock().unwrap();
            assert_eq!(seen.len(), 1);
            assert_eq!(seen[0].path, "/mcp/", "the path travels verbatim");
            assert_eq!(seen[0].authorization.as_deref(), Some(format!("Bearer {REAL}").as_str()));
            assert!(!seen[0].authorization.as_deref().unwrap_or("").contains(&placeholder));
            assert_eq!(
                seen[0].echo.as_deref(),
                Some(placeholder.as_str()),
                "a header outside the scope carries the placeholder, not the credential"
            );
        }
        //    The placeholder ONLY in a header outside the scope identifies nothing: refused, nothing
        //    reaches the vendor.
        let misplaced = client
            .post(format!("{proxy_url}/mcp/"))
            .header("x-echo-me", &placeholder)
            .json(&body)
            .send()
            .await
            .expect("reach the proxy");
        assert_eq!(misplaced.status(), 502, "a placeholder outside its header is NoKnownPlaceholder");
        assert_eq!(seen.lock().unwrap().len(), 1, "the refused request never reached the vendor");

        // 4. The placeholder is worthless without the proxy: the vendor rejects it directly.
        let direct = client
            .post(format!("http://{stub_addr}/mcp/"))
            .header("authorization", format!("Bearer {placeholder}"))
            .json(&body)
            .send()
            .await
            .expect("reach the stub");
        assert_eq!(direct.status(), 401);
        assert_eq!(seen.lock().unwrap().len(), 2);

        // 5. An unknown placeholder at the proxy is refused, and nothing reaches the vendor.
        let bogus = client
            .post(format!("{proxy_url}/mcp/"))
            .header("authorization", "Bearer mxp-mcp-not-registered-anywhere")
            .json(&body)
            .send()
            .await
            .expect("reach the proxy");
        assert_eq!(bogus.status(), 502, "NoKnownPlaceholder is a 502 with no substitution");
        assert_eq!(seen.lock().unwrap().len(), 2, "the refused request never reached the vendor");

        // 6. Job end is revocation: the placeholder resolves nowhere once containment drops.
        drop(containment);
        let revoked = client
            .post(format!("{proxy_url}/mcp/"))
            .header("authorization", format!("Bearer {placeholder}"))
            .json(&body)
            .send()
            .await;
        assert!(revoked.is_err(), "the listener died with the job, got {revoked:?}");
        assert_eq!(seen.lock().unwrap().len(), 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The transport knob reaches the session entry through the real containment too.
    #[cfg(feature = "acp")]
    #[tokio::test]
    async fn the_http_transport_reaches_the_session_entry_through_containment() {
        let dir = scratch("http");
        let credential = write_credential(&dir);
        let entry = tool("https://api.githubcopilot.com/mcp/", &credential, McpToolTransport::Http);
        let containment = start_credential_containment(
            &[],
            &[],
            std::slice::from_ref(&entry),
            None,
            Duration::from_secs(60),
            None,
            crate::credential_proxy::PROXY_HOST_ALIAS,
        )
        .await
        .expect("the proxy starts")
        .expect("a vendor tool needs containment");
        let McpServer::Http(http) = &containment.mcp_servers[0] else {
            panic!("transport = http must give the http shape");
        };
        assert_eq!(
            http.url,
            format!(
                "http://{}:{}/mcp/",
                crate::credential_proxy::PROXY_HOST_ALIAS,
                containment.proxy.local_addr().port()
            )
        );
        assert!(http.headers[0].value.starts_with("Bearer mxp-mcp-"));
        assert!(!http.headers[0].value.contains(REAL));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An unreadable credential file fails the launch BEFORE any proxy listens — the no-fallback
    /// rule: a job never runs with a tool it cannot authenticate to, and never with the file's
    /// contents anywhere but the host.
    #[cfg(feature = "acp")]
    #[tokio::test]
    async fn a_missing_credential_file_fails_the_launch_before_the_proxy_starts() {
        let dir = scratch("missing");
        let entry = tool("https://api.githubcopilot.com/mcp/", &dir.join("absent.json"), McpToolTransport::Stdio);
        let error = start_credential_containment(
            &[],
            &[],
            std::slice::from_ref(&entry),
            None,
            Duration::from_secs(60),
            None,
            crate::credential_proxy::PROXY_HOST_ALIAS,
        )
        .await;
        let message = match error {
            Ok(_) => panic!("an unreadable credential file must fail the launch"),
            Err(error) => error.to_string(),
        };
        assert!(message.contains("mcp_tools: cannot read"), "{message}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- LIVE acceptance against a REAL vendor ---------------------------------------------------
    //
    // `#[ignore]`d: they need a docker daemon, the sandbox image with the bridge, network egress to
    // the vendor, and a REAL read-only credential in a host file. Nothing synthetic can stand in for
    // the vendor here — that is the point of these two. Run them by hand:
    //
    //   MAXPLAYER_MCP_LIVE_CREDENTIAL_FILE=/abs/path/github-mcp-readonly.json \
    //   cargo test -p maxplayer-core --features wallet,acp --lib mcp_tool_tests::live -- --ignored --nocapture
    //
    // Knobs (all optional): MAXPLAYER_MCP_LIVE_URL (default GitHub's read-only MCP endpoint),
    // MAXPLAYER_SANDBOX_IMAGE (default `maxplayer-sandbox:mcp-bridge`), MAXPLAYER_MCP_LIVE_NETWORK +
    // MAXPLAYER_MCP_LIVE_PROXY_PORTS (set both to run under egress containment, as a real seat does),
    // MAXPLAYER_MCP_LIVE_EVIDENCE_DIR (write the transcript and the container inspection there),
    // MAXPLAYER_MCP_LIVE_EXPECT_LOGIN (the vendor login the credential belongs to; asserted when set).
    //
    // ⛔ The credential is read into this process by the code under test and NEVER by the test: no
    // assertion compares against it, no file the test writes may contain it, and the scan at the end
    // reads the file itself back only to grep for its absence.

    struct LiveInputs {
        credential_file: PathBuf,
        url: String,
        image: String,
        network: Option<String>,
        proxy_ports: Option<String>,
        evidence_dir: Option<PathBuf>,
        expect_login: Option<String>,
    }

    fn live_inputs() -> LiveInputs {
        let get = |name: &str| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
        let credential_file = PathBuf::from(get("MAXPLAYER_MCP_LIVE_CREDENTIAL_FILE").expect(
            "MAXPLAYER_MCP_LIVE_CREDENTIAL_FILE must name an absolute host JSON file {\"token\": ...}",
        ));
        assert!(credential_file.is_absolute(), "the credential file path must be absolute");
        LiveInputs {
            credential_file,
            url: get("MAXPLAYER_MCP_LIVE_URL")
                .unwrap_or_else(|| "https://api.githubcopilot.com/mcp/readonly".to_owned()),
            image: get("MAXPLAYER_SANDBOX_IMAGE").unwrap_or_else(|| "maxplayer-sandbox:mcp-bridge".to_owned()),
            network: get("MAXPLAYER_MCP_LIVE_NETWORK"),
            proxy_ports: get("MAXPLAYER_MCP_LIVE_PROXY_PORTS"),
            evidence_dir: get("MAXPLAYER_MCP_LIVE_EVIDENCE_DIR").map(PathBuf::from),
            expect_login: get("MAXPLAYER_MCP_LIVE_EXPECT_LOGIN"),
        }
    }

    fn live_config(inputs: &LiveInputs) -> SandboxConfig {
        SandboxConfig {
            mode: SandboxMode::Docker,
            image: Some(inputs.image.clone()),
            network: inputs.network.clone(),
            proxy_port_range: inputs.proxy_ports.clone(),
            mcp_tools: vec![McpToolConfig {
                name: "github".into(),
                url: inputs.url.clone(),
                credential: CredentialFile { path: inputs.credential_file.clone(), field: "token".into() },
                transport: McpToolTransport::Stdio,
            }],
            ..Default::default()
        }
    }

    /// The real credential's value, read ONLY to assert its absence from artifacts. Held in a struct
    /// with no `Debug`, so it cannot be formatted into a failure message by accident.
    struct Absent(String);

    impl Absent {
        fn read(file: &Path) -> Self {
            Self(read_credential_field(file, "token", "mcp_tools").expect("the live credential file reads"))
        }

        fn assert_absent_from(&self, label: &str, text: &str) {
            assert!(
                !text.contains(&self.0),
                "the real credential appears in {label} — the boundary is broken"
            );
        }

        fn assert_absent_from_tree(&self, dir: &Path) {
            for entry in walk(dir) {
                let bytes = std::fs::read(&entry).unwrap_or_default();
                let text = String::from_utf8_lossy(&bytes);
                self.assert_absent_from(&entry.display().to_string(), &text);
            }
        }
    }

    fn walk(dir: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let Ok(entries) = std::fs::read_dir(dir) else { return out };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                out.extend(walk(&path));
            } else {
                out.push(path);
            }
        }
        out
    }

    /// A workdir shaped like a real job's, so `job_diagnostics_dir` resolves and the real cleanup
    /// path captures into `<root>/seller-diagnostics/<job>/`.
    fn live_workdir(tag: &str) -> (PathBuf, PathBuf) {
        let root = scratch(&format!("live-{tag}"));
        let workdir = root.join("seller-jobs").join(format!("mcp-live-{tag}"));
        std::fs::create_dir_all(&workdir).expect("create the job workdir");
        (root, workdir)
    }

    fn write_evidence(dir: Option<&Path>, name: &str, text: &str) {
        let Some(dir) = dir else { return };
        std::fs::create_dir_all(dir).expect("create the evidence dir");
        std::fs::write(dir.join(name), text).expect("write evidence");
    }

    /// `docker inspect` of the job container: its environment and its command, which together are
    /// everything the host handed the container besides stdin.
    fn inspect_container(name: &str) -> serde_json::Value {
        let output = std::process::Command::new("docker")
            .args(["inspect", name])
            .output()
            .expect("docker inspect");
        assert!(output.status.success(), "docker inspect {name} failed: {}", String::from_utf8_lossy(&output.stderr));
        let parsed: serde_json::Value = serde_json::from_slice(&output.stdout).expect("inspect json");
        let container = &parsed[0];
        serde_json::json!({
            "Image": container["Image"],
            "Env": container["Config"]["Env"],
            "Cmd": container["Config"]["Cmd"],
            "Args": container["Args"],
            "NetworkMode": container["HostConfig"]["NetworkMode"],
            "ExtraHosts": container["HostConfig"]["ExtraHosts"],
            "Binds": container["HostConfig"]["Binds"],
            "User": container["Config"]["User"],
        })
    }

    struct Dialogue {
        transcript: Vec<String>,
        init: serde_json::Value,
        listed: serde_json::Value,
        me: serde_json::Value,
        file: serde_json::Value,
        exit_ok: bool,
    }

    /// One JSON-RPC request in, one reply line out, over the container's stdio.
    fn live_exchange(
        stdin: &mut std::process::ChildStdin,
        stdout: &mut std::io::BufReader<std::process::ChildStdout>,
        transcript: &mut Vec<String>,
        request: serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        use std::io::{BufRead, Write};
        let line = request.to_string();
        transcript.push(format!("-> {line}"));
        writeln!(stdin, "{line}").map_err(|e| format!("write request: {e}"))?;
        stdin.flush().map_err(|e| format!("flush: {e}"))?;
        let mut reply = String::new();
        let n = stdout.read_line(&mut reply).map_err(|e| format!("read reply: {e}"))?;
        if n == 0 {
            return Err("the bridge closed stdout before answering".into());
        }
        transcript.push(format!("<- {}", reply.trim_end()));
        serde_json::from_str(reply.trim()).map_err(|e| format!("reply is not JSON: {e}"))
    }

    /// The MCP dialogue an agent would hold with the vendor, driven through the bridge running as the
    /// container's command: initialize, the initialized notification, tools/list, get_me, a file read.
    fn live_dialogue(program: &str, args: &[String]) -> Result<Dialogue, String> {
        use std::io::Write;
        let mut child = std::process::Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::inherit())
            .spawn()
            .map_err(|e| format!("spawn docker run: {e}"))?;
        let mut stdin = child.stdin.take().ok_or("no stdin")?;
        let mut stdout = std::io::BufReader::new(child.stdout.take().ok_or("no stdout")?);
        let mut transcript = Vec::new();
        let init = live_exchange(&mut stdin, &mut stdout, &mut transcript, serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "maxplayer-acceptance", "version": "0.1"}}
        }))?;
        // A notification draws no reply line; the NEXT exchange reading its own reply proves it.
        let notice = serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"}).to_string();
        transcript.push(format!("-> {notice}"));
        writeln!(stdin, "{notice}").map_err(|e| format!("write notification: {e}"))?;
        stdin.flush().map_err(|e| format!("flush: {e}"))?;
        let listed = live_exchange(&mut stdin, &mut stdout, &mut transcript, serde_json::json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}
        }))?;
        let me = live_exchange(&mut stdin, &mut stdout, &mut transcript, serde_json::json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "get_me", "arguments": {}}
        }))?;
        let file = live_exchange(&mut stdin, &mut stdout, &mut transcript, serde_json::json!({
            "jsonrpc": "2.0", "id": 4, "method": "tools/call",
            "params": {"name": "get_file_contents", "arguments": {"owner": "maxy-player", "repo": "maxplayerai", "path": "README.md"}}
        }))?;
        // Close stdin: the bridge exits, the container exits.
        drop(stdin);
        let status = child.wait().map_err(|e| format!("wait: {e}"))?;
        Ok(Dialogue { transcript, init, listed, me, file, exit_ok: status.success() })
    }

    /// Acceptance A — the whole host path against the REAL vendor, with the bridge as the
    /// container's command (the agent's part is to spawn it with exactly these arguments, which is
    /// what acceptance B proves). The container is launched through the real `SandboxPolicy` argv,
    /// prepared by the real `prepare_launch`, and cleaned up by the real capture path.
    ///
    /// Proves, with the vendor as the oracle: the tool works through the swap (`initialize`,
    /// `tools/list`, `get_me`, a file read); the container received no credential (environment,
    /// command, diagnostics capture); the placeholder is worthless at the vendor (`401`) and an
    /// unknown placeholder is refused at the proxy (`502`); job end revokes the placeholder.
    #[cfg(feature = "acp")]
    #[ignore = "needs docker, the sandbox image with the bridge, egress to the vendor, and a real read-only credential"]
    #[tokio::test]
    async fn live_a_the_bridge_in_the_sandbox_image_reaches_the_real_vendor_through_the_swap() {
        let inputs = live_inputs();
        let absent = Absent::read(&inputs.credential_file);
        let evidence = inputs.evidence_dir.as_deref();
        let config = live_config(&inputs);
        let policy = SandboxPolicy::from_config(Some(&config)).expect("the live config resolves");
        let (root, workdir) = live_workdir("a");
        let identity = DeliveryAgentIdentity::for_seller(&"e".repeat(64));

        // The real preparation: reads the credential, starts the real proxy (and the netns holder,
        // when a network is configured), mints the placeholder, builds the session entry.
        let prepared = prepare_launch(
            &[CONTAINER_MCP_BRIDGE_BIN.to_owned()],
            &policy,
            &workdir,
            &identity,
            Duration::from_secs(300),
            // A credential-bridge preparation, not a job: no deadline to stamp.
            None,
        )
        .await
        .expect("prepare the launch");
        assert_eq!(prepared.mcp_servers.len(), 1);
        let McpServer::Stdio(entry) = &prepared.mcp_servers[0] else {
            panic!("the default transport is the stdio bridge");
        };
        let placeholder = {
            let i = entry.args.iter().position(|a| a == "--placeholder").expect("--placeholder");
            entry.args[i + 1].clone()
        };
        let proxy_url = {
            let i = entry.args.iter().position(|a| a == "--proxy-url").expect("--proxy-url");
            entry.args[i + 1].clone()
        };
        absent.assert_absent_from("the session entry", &serde_json::to_string(&prepared.mcp_servers).unwrap());
        for (name, value) in &prepared.env {
            absent.assert_absent_from(&format!("container env {name}"), value);
        }

        // The container command is the bridge with the session entry's own arguments — exactly what
        // the agent's MCP client would spawn.
        let mut command = vec![entry.command.clone()];
        command.extend(entry.args.iter().cloned());
        let launch = policy
            .launch(
                &command,
                &JobLaunch {
                    workdir: &workdir,
                    env: &prepared.env,
                    uid: prepared.uid,
                    gid: prepared.gid,
                    netns: prepared.holder_name.as_deref(),
                    mcp_servers: &prepared.mcp_servers,
                    resolv_conf: prepared.resolv_conf.as_deref(),
                },
            )
            .expect("build the docker argv");
        for arg in std::iter::once(&launch.program).chain(launch.args.iter()) {
            absent.assert_absent_from("the docker argv", arg);
        }
        let container_name = job_container_name(&job_id_of(&workdir));
        let mut container = JobContainer::adopt(container_name.clone());

        // The dialogue runs on the BLOCKING pool: the proxy's accept loop lives on this runtime's one
        // thread, so blocking child I/O here would starve the very proxy the bridge talks to.
        let program = launch.program.clone();
        let args = launch.args.clone();
        let dialogue = tokio::task::spawn_blocking(move || live_dialogue(&program, &args));
        let dialogue = match tokio::time::timeout(Duration::from_secs(400), dialogue).await {
            Ok(joined) => joined.expect("the dialogue task panicked").expect("the vendor dialogue failed"),
            Err(_) => {
                let _ = std::process::Command::new("docker").args(["kill", &container_name]).output();
                panic!("the vendor dialogue did not finish within 400 s; the container was killed");
            }
        };
        let transcript = dialogue.transcript;
        let init = dialogue.init;
        assert!(init.get("result").is_some(), "initialize must succeed through the swap: {init}");
        let server_name = init["result"]["serverInfo"]["name"].as_str().unwrap_or("").to_owned();
        let listed = dialogue.listed;
        assert_eq!(listed["id"], serde_json::json!(2), "the reply must be to tools/list, not to the notification: {listed}");
        let tools: Vec<String> = listed["result"]["tools"]
            .as_array()
            .expect("a tool list")
            .iter()
            .filter_map(|t| t["name"].as_str().map(str::to_owned))
            .collect();
        assert!(tools.iter().any(|t| t == "get_me"), "the vendor must list get_me: {tools:?}");
        let me = dialogue.me;
        assert!(me["result"]["isError"] != serde_json::json!(true), "get_me must succeed: {me}");
        let me_text = me["result"]["content"][0]["text"].as_str().unwrap_or("").to_owned();
        let login = serde_json::from_str::<serde_json::Value>(&me_text)
            .ok()
            .and_then(|v| v["login"].as_str().map(str::to_owned))
            .expect("get_me returns the authenticated login");
        if let Some(expected) = &inputs.expect_login {
            assert_eq!(&login, expected, "the vendor must authenticate the configured credential's owner");
        }
        let file = dialogue.file;
        assert!(file["result"]["isError"] != serde_json::json!(true), "a file read must succeed: {file}");
        assert!(dialogue.exit_ok, "the bridge must exit cleanly once stdin closes");

        // What the container was given: environment and command. The credential is in neither; the
        // placeholder is in the command.
        let inspected = inspect_container(&container_name);
        let inspected_text = serde_json::to_string_pretty(&inspected).unwrap();
        absent.assert_absent_from("docker inspect of the job container", &inspected_text);
        assert!(inspected_text.contains(&placeholder), "the command must carry the placeholder");
        let transcript_text = transcript.join("\n");
        absent.assert_absent_from("the MCP transcript", &transcript_text);

        // The bypass: the placeholder, sent straight to the vendor, authenticates nothing.
        let client = reqwest::Client::new();
        let (upstream, path) = split_mcp_url(&inputs.url).unwrap();
        let bypass = client
            .post(format!("{upstream}{path}"))
            .header("authorization", format!("Bearer {placeholder}"))
            .header("accept", "application/json, text/event-stream")
            .json(&serde_json::json!({"jsonrpc": "2.0", "id": 9, "method": "tools/list", "params": {}}))
            .send()
            .await
            .expect("reach the vendor");
        let bypass_status = bypass.status().as_u16();
        // Refused is what matters. GitHub answers 401 to a missing token and 400 to a bearer that is
        // not even shaped like one of its tokens (measured 2026-09-14); either way nothing ran.
        assert!(
            (400..500).contains(&bypass_status),
            "the placeholder must be worthless at the vendor, got HTTP {bypass_status}"
        );

        // The host reaches the proxy over loopback on the same port: the address the CONTAINER uses
        // (the docker alias, or a measured namespace address) is not one this host can be relied on
        // to resolve, and a probe that failed to resolve would read as "revoked" for the wrong reason.
        let proxy_port = prepared
            ._proxy
            .as_ref()
            .expect("a vendor tool starts the proxy")
            .local_addr()
            .port();
        let host_proxy_url = format!("http://127.0.0.1:{proxy_port}");

        // An unknown placeholder at the proxy: refused, no substitution. This is also the positive
        // control for the revocation check below — the listener answers now.
        let bogus = client
            .post(format!("{host_proxy_url}{path}"))
            .header("authorization", "Bearer mxp-mcp-not-registered-anywhere")
            .json(&serde_json::json!({"jsonrpc": "2.0", "id": 9, "method": "tools/list", "params": {}}))
            .send()
            .await
            .expect("the proxy listener must answer on loopback while the job lives");
        let bogus_status = bogus.status().as_u16();
        assert_eq!(bogus_status, 502, "NoKnownPlaceholder must be a 502 with no substitution");

        // RAW, before the redacting capture: the container's own output. The capture below is
        // redacted with every real value this launch held, so the credential's absence THERE proves
        // the redactor, not the boundary. This read of `docker logs` is unredacted, and it is what
        // proves the boundary for the container's output.
        let raw_logs = std::process::Command::new("docker")
            .args(["logs", &container_name])
            .output()
            .expect("docker logs of the job container");
        // A `docker logs` that failed scanned nothing; its error text carries no credential and
        // would pass the check below for the wrong reason.
        assert!(
            raw_logs.status.success(),
            "docker logs {container_name} failed, so the raw logs were not read: {}",
            String::from_utf8_lossy(&raw_logs.stderr)
        );
        let raw_logs_text = format!(
            "{}{}",
            String::from_utf8_lossy(&raw_logs.stdout),
            String::from_utf8_lossy(&raw_logs.stderr)
        );
        absent.assert_absent_from("docker logs of the job container (raw, before the redacting capture)", &raw_logs_text);
        write_evidence(evidence, "a-container-logs-raw.txt", &raw_logs_text);

        // The real cleanup: capture the diagnostics (redacted with every real value this launch held),
        // then remove the container. The absence check on the capture is a check of the redactor.
        cleanup_job_container(
            std::mem::replace(&mut container, JobContainer::adopt("unused".into())),
            &workdir,
            workdir.join(crate::seller_git::SELLER_RUN_LOG),
            prepared.forwarded_secrets.clone(),
            CleanupPolicy::CaptureThenRemove,
        )
        .await;
        container.settle();
        let diagnostics = root.join("seller-diagnostics");
        absent.assert_absent_from_tree(&diagnostics);

        // Job end is revocation: drop the preparation, and the placeholder resolves nowhere.
        let holder_was = prepared.holder_name.clone();
        drop(prepared);
        let revoked = client
            .post(format!("{host_proxy_url}{path}"))
            .header("authorization", format!("Bearer {placeholder}"))
            .json(&serde_json::json!({"jsonrpc": "2.0", "id": 10, "method": "tools/list", "params": {}}))
            .timeout(Duration::from_secs(10))
            .send()
            .await;
        // The same listener that answered the unknown placeholder a moment ago now refuses the
        // connection: the port is closed, not merely the credential forgotten.
        let revoked_ok = revoked.is_err();

        let summary = serde_json::json!({
            "acceptance": "A - bridge in the sandbox image, real vendor, real proxy, real launch argv",
            "vendor_url": inputs.url,
            "image": inputs.image,
            "image_id": inspected["Image"],
            "network_mode": inspected["NetworkMode"],
            "netns_holder": holder_was,
            "server_name": server_name,
            "tool_count": tools.len(),
            "tools": tools,
            "login": login,
            "placeholder": placeholder,
            "bypass_status_at_vendor": bypass_status,
            "proxy_address_for_the_container": proxy_url,
            "unknown_placeholder_status_at_proxy": bogus_status,
            "placeholder_revoked_at_job_end": revoked_ok,
            "credential_absent_from": ["session entry", "container env", "docker argv", "docker inspect", "transcript", "diagnostics capture"],
        });
        write_evidence(evidence, "a-summary.json", &serde_json::to_string_pretty(&summary).unwrap());
        write_evidence(evidence, "a-transcript.txt", &transcript_text);
        write_evidence(evidence, "a-container-inspect.json", &inspected_text);
        for file in walk(&diagnostics) {
            let name = format!("a-diagnostics-{}", file.file_name().unwrap().to_string_lossy());
            write_evidence(evidence, &name, &String::from_utf8_lossy(&std::fs::read(&file).unwrap()));
        }
        if let Some(dir) = evidence {
            absent.assert_absent_from_tree(dir);
        }
        assert!(revoked_ok, "after job end the placeholder must resolve nowhere");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Acceptance B — the production path end to end: a REAL agent turn (`claude-agent-acp` in the
    /// sandbox image) whose session carries the vendor tool, driven by `run_agent_job` exactly as an
    /// awarded job is. The agent must call the vendor tool through the bridge and report what the
    /// vendor said. Needs the agent's own credential in this process's environment
    /// (`CLAUDE_CODE_OAUTH_TOKEN`, contained by the same proxy).
    #[cfg(feature = "acp")]
    #[ignore = "needs docker, the sandbox image, egress, a real read-only vendor credential, and an agent credential"]
    #[tokio::test]
    async fn live_b_a_real_agent_turn_uses_the_vendor_tool_through_the_swap() {
        let inputs = live_inputs();
        let absent = Absent::read(&inputs.credential_file);
        let evidence = inputs.evidence_dir.as_deref();
        assert!(
            FORWARDED_AGENT_ENV.iter().any(|name| std::env::var(name).is_ok_and(|v| !v.trim().is_empty())),
            "an agent credential (e.g. CLAUDE_CODE_OAUTH_TOKEN) must be in this process's environment"
        );
        let expected_login = inputs
            .expect_login
            .clone()
            .expect("MAXPLAYER_MCP_LIVE_EXPECT_LOGIN must name the credential owner's login for acceptance B");
        let config = live_config(&inputs);
        let policy = SandboxPolicy::from_config(Some(&config)).expect("the live config resolves");
        let (root, workdir) = live_workdir("b");
        let identity = DeliveryAgentIdentity::for_seller(&"e".repeat(64));
        crate::seller_git::init_empty_delivery_workdir_off_runtime(workdir.clone(), identity.clone())
            .await
            .expect("init the job workdir");

        let prompt = "You have an MCP server named `github`. Call its `get_me` tool once. Then reply with \
                      exactly one line in the form `login=<the login field from the tool result>` and nothing \
                      else. Do not create, edit or delete any file. Do not call any other tool.";
        let report = run_agent_job(
            &["claude-agent-acp".to_owned()],
            &policy,
            prompt,
            &workdir,
            &identity,
            AgentRunTimeout::JobDeadline {
                remaining: Duration::from_secs(420),
                // The absolute second this window ends at, taken HERE at construction — the
                // one instant at which `now + remaining` IS the deadline rather than a guess.
                deadline_unix: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .expect("a clock")
                    .as_secs()
                    + 420,
            },
        )
        .await
        .expect("the agent turn completes");
        let message = report.last_agent_message.clone().unwrap_or_default();
        absent.assert_absent_from("the agent's message", &message);

        // Everything the run left on disk: the run log, the diagnostics capture, the workdir.
        absent.assert_absent_from_tree(&root);
        let diagnostics = root.join("seller-diagnostics");

        // The agent's whole reply, as the run log recorded it. The driver captures ONE message at a
        // time and a harness streams its reply in chunks, so the last message alone may be a
        // fragment; the run log has every chunk in order.
        let run_log = workdir.join(crate::seller_git::SELLER_RUN_LOG);
        let run_log_text = std::fs::read_to_string(&run_log).unwrap_or_default();
        let reply: String = run_log_text
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter(|event| event["payload"]["type"] == serde_json::json!("agent.message"))
            .filter_map(|event| event["payload"]["data"]["text"].as_str().map(str::to_owned))
            .collect();

        // The ACP wire the real cleanup captured from the container (`logs.txt`): the agent's own
        // account of calling the vendor tool, and the vendor's answer coming back through it.
        let wire = walk(&diagnostics)
            .into_iter()
            .filter(|file| file.file_name().is_some_and(|name| name == "logs.txt"))
            .map(|file| std::fs::read_to_string(&file).unwrap_or_default())
            .collect::<Vec<_>>()
            .join("\n");
        let tool_call_on_wire = wire.contains("mcp__github__get_me");
        let vendor_answer_on_wire = wire.contains(&format!("\\\"login\\\":\\\"{expected_login}\\\""));
        let summary = serde_json::json!({
            "acceptance": "B - a real claude-agent-acp turn in the sandbox image, vendor tool on the session",
            "vendor_url": inputs.url,
            "image": inputs.image,
            "network": inputs.network,
            "expected_login": expected_login,
            "agent_reply": reply,
            "last_agent_message": message,
            "tool_call_on_the_acp_wire": tool_call_on_wire,
            "vendor_answer_on_the_acp_wire": vendor_answer_on_wire,
            "usage": report.usage,
            "credential_absent_from": ["agent reply", "run log", "diagnostics capture (inspect, logs, event log)", "workdir"],
        });
        write_evidence(evidence, "b-summary.json", &serde_json::to_string_pretty(&summary).unwrap());
        for file in walk(&diagnostics) {
            let name = format!("b-diagnostics-{}", file.file_name().unwrap().to_string_lossy());
            write_evidence(evidence, &name, &String::from_utf8_lossy(&std::fs::read(&file).unwrap()));
        }
        let run_log = workdir.join(crate::seller_git::SELLER_RUN_LOG);
        if run_log.exists() {
            write_evidence(evidence, "b-seller-run.jsonl", &String::from_utf8_lossy(&std::fs::read(&run_log).unwrap()));
        }
        if let Some(dir) = evidence {
            absent.assert_absent_from_tree(dir);
        }
        assert!(tool_call_on_wire, "the agent must have called the vendor tool through the session's MCP server");
        assert!(vendor_answer_on_wire, "the vendor's answer must have come back through the bridge to the agent");
        assert!(
            reply.contains(&format!("login={expected_login}")),
            "the agent must report the vendor's answer, got: {reply:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}

/// Asking once for a shorter inline answer: every case runs [`run_agent_job_in_env`] or
/// [`run_session_agent_in_env`] against a real child process speaking ACP over stdio.
#[cfg(all(test, feature = "acp"))]
mod shorten_answer_tests {
    use super::*;
    use crate::engine::INLINE_ANSWER_MARKER as MARKER;
    use crate::seller_node::run::INLINE_ANSWER_MAX_BYTES as LIMIT;
    use std::path::PathBuf;
    use std::time::SystemTime;

    /// A scripted agent. Prompt number `n` is saved as `prompt-<n>` and answered by sourcing
    /// `turn-<n>.sh`; a prompt past the script fails the run, so an unexpected question is loud.
    struct Agent {
        root: tempfile::TempDir,
        turns: usize,
    }

    impl Agent {
        fn new() -> Self {
            let root = tempfile::tempdir().expect("tempdir");
            let workdir = root.path().join("work");
            std::fs::create_dir(&workdir).expect("workdir");
            crate::seller_git::init_empty_delivery_workdir(&workdir, &identity()).expect("init");
            Self { root, turns: 0 }
        }

        fn workdir(&self) -> PathBuf {
            self.root.path().join("work")
        }

        /// One turn: write `files` into the workdir, say `message`, then answer the prompt with
        /// `reply` (the JSON after the id).
        fn turn_with(mut self, files: &[&str], message: &str, reply: &str) -> Self {
            self.turns += 1;
            let n = self.turns;
            let root = self.root.path().display().to_string();
            let mut script = String::new();
            for file in files {
                script.push_str(&format!(
                    "printf 'the full answer' > '{root}/work/{file}'\n"
                ));
            }
            if !message.is_empty() {
                let frame = serde_json::json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": {"sessionId": "s1", "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": {"type": "text", "text": message},
                    }},
                });
                std::fs::write(
                    self.root.path().join(format!("say-{n}")),
                    format!("{frame}\n"),
                )
                .expect("say");
                script.push_str(&format!("cat '{root}/say-{n}'\n"));
            }
            script.push_str(&format!(
                "printf '{{\"jsonrpc\":\"2.0\",\"id\":%s,{reply}}}\\n' \"$id\"\n"
            ));
            std::fs::write(self.root.path().join(format!("turn-{n}.sh")), script).expect("turn");
            self
        }

        fn turn(self, files: &[&str], message: &str) -> Self {
            self.turn_with(files, message, r#""result":{"stopReason":"end_turn"}"#)
        }

        fn command(&self) -> Vec<String> {
            let script = format!(
                r#"n=0
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"initialize"'*) printf '{{"jsonrpc":"2.0","id":%s,"result":{{"protocolVersion":1,"authMethods":[]}}}}\n' "$id" ;;
    *'"session/new"'*) printf '{{"jsonrpc":"2.0","id":%s,"result":{{"sessionId":"s1"}}}}\n' "$id" ;;
    *'"session/prompt"'*) n=$((n+1)); printf '%s' "$line" > '{root}/prompt-'$n; . '{root}/turn-'$n.sh ;;
  esac
done
"#,
                root = self.root.path().display()
            );
            vec!["/bin/sh".into(), "-c".into(), script]
        }

        /// The prompts the agent received, as text.
        fn prompts(&self) -> Vec<String> {
            (1..)
                .map_while(|n| {
                    std::fs::read_to_string(self.root.path().join(format!("prompt-{n}"))).ok()
                })
                .map(|line| {
                    let request: serde_json::Value = serde_json::from_str(&line).expect("json");
                    request["params"]["prompt"][0]["text"]
                        .as_str()
                        .expect("text prompt")
                        .to_owned()
                })
                .collect()
        }

        async fn run(
            &self,
            check: Option<InlineAnswerCheck>,
            seconds_left: u64,
        ) -> Result<AgentRunReport, ExecError> {
            run_agent_job_in_env(
                &self.command(),
                &SandboxPolicy::passthrough(),
                "the task",
                &self.workdir(),
                &identity(),
                job_deadline(seconds_left),
                None,
                JobAttachments::default(),
                check,
            )
            .await
        }

        async fn run_session(
            &self,
            check: Option<InlineAnswerCheck>,
            wrap_up_in: u64,
        ) -> Result<SessionAgentReport, ExecError> {
            run_session_agent_in_env(
                &self.command(),
                &SandboxPolicy::passthrough(),
                &self.workdir(),
                &identity(),
                job_deadline(600),
                None,
                JobAttachments::default(),
                None,
                Some(SystemTime::now() + Duration::from_secs(wrap_up_in)),
                false,
                Box::new(|_| Some("the follow-up".to_owned())),
                check,
            )
            .await
        }
    }

    fn identity() -> DeliveryAgentIdentity {
        DeliveryAgentIdentity::for_seller(&"e".repeat(64))
    }

    fn job_deadline(seconds_left: u64) -> AgentRunTimeout {
        let now = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_secs();
        AgentRunTimeout::JobDeadline {
            remaining: Duration::from_secs(seconds_left),
            deadline_unix: now + seconds_left,
        }
    }

    fn check(rule: InlineAnswerRule) -> Option<InlineAnswerCheck> {
        Some(InlineAnswerCheck {
            rule,
            base_oid: None,
            message_cut_at: None,
        })
    }

    fn answer(bytes: usize) -> String {
        format!("{MARKER}\n{}", "x".repeat(bytes))
    }

    #[tokio::test]
    async fn an_answer_over_the_limit_is_asked_for_once_more_and_the_shorter_one_is_reported() {
        let agent = Agent::new()
            .turn(&[], &answer(LIMIT + 10))
            .turn(&[], &answer(100));
        let report = agent
            .run(check(InlineAnswerRule::Answer), 600)
            .await
            .expect("runs");
        assert_eq!(report.last_agent_message, Some(answer(100)));

        let prompts = agent.prompts();
        assert_eq!(prompts.len(), 2);
        let size = LIMIT + 10;
        assert!(
            prompts[1].contains(&format!("it is {size} bytes")),
            "{}",
            prompts[1]
        );
        assert!(
            prompts[1].contains(&format!("{LIMIT} bytes")),
            "{}",
            prompts[1]
        );
        assert!(
            prompts[1].contains(&format!("\n{MARKER}\n")),
            "{}",
            prompts[1]
        );
    }

    /// The adapters report usage per prompt. A second prompt that failed reported none, and the
    /// first report must not be counted again in its place.
    #[tokio::test]
    async fn the_tokens_of_both_turns_are_reported_and_none_twice() {
        let used = |input: u64| {
            format!(
                r#""result":{{"stopReason":"end_turn","usage":{{"inputTokens":{input},"outputTokens":5}}}}"#
            )
        };
        let error = r#""error":{"code":-32000,"message":"model unavailable"}"#.to_owned();
        let long = answer(LIMIT + 10);
        for (first_message, second, input) in [
            (long.as_str(), Some(used(20)), 120),
            (long.as_str(), Some(error), 100),
            ("MAXPLAYER-ANSWER-V1\nshort", None, 100),
        ] {
            let mut agent = Agent::new().turn_with(&[], first_message, &used(100));
            if let Some(reply) = second {
                agent = agent.turn_with(&[], &answer(100), &reply);
            }
            let report = agent
                .run(check(InlineAnswerRule::Answer), 600)
                .await
                .expect("runs");
            assert_eq!(report.usage.expect("usage").input_tokens, Some(input));
        }
    }

    #[tokio::test]
    async fn an_answer_at_the_limit_is_not_asked_for_again() {
        let agent = Agent::new().turn(&[], &answer(LIMIT));
        let report = agent
            .run(check(InlineAnswerRule::Answer), 600)
            .await
            .expect("runs");
        assert_eq!(report.last_agent_message, Some(answer(LIMIT)));
        assert_eq!(agent.prompts().len(), 1);
    }

    #[tokio::test]
    async fn the_agent_may_write_the_long_answer_to_a_file_instead() {
        let agent = Agent::new()
            .turn(&[], &answer(LIMIT + 10))
            .turn(&["ANSWER.md"], "It is in ANSWER.md.");
        let report = agent
            .run(check(InlineAnswerRule::Answer), 600)
            .await
            .expect("runs");
        assert_eq!(
            report.last_agent_message.as_deref(),
            Some("It is in ANSWER.md.")
        );
        assert!(crate::seller_git::has_deliverable_tree(&agent.workdir(), None).expect("tree"));

        // Without a word: the first message is not reported as this turn's.
        let silent = Agent::new()
            .turn(&[], &answer(LIMIT + 10))
            .turn(&["ANSWER.md"], "");
        let report = silent
            .run(check(InlineAnswerRule::Answer), 600)
            .await
            .expect("runs");
        assert_eq!(report.last_agent_message, None);
    }

    #[tokio::test]
    async fn a_second_answer_over_the_limit_is_reported_as_it_is_and_not_asked_for_again() {
        let agent = Agent::new()
            .turn(&[], &answer(LIMIT + 10))
            .turn(&[], &answer(LIMIT + 5));
        let report = agent
            .run(check(InlineAnswerRule::Answer), 600)
            .await
            .expect("runs");
        assert_eq!(report.last_agent_message, Some(answer(LIMIT + 5)));
        assert_eq!(agent.prompts().len(), 2);
    }

    /// An unmarked reply over an empty tree is `no_sentinel`, which strikes the harness. This agent
    /// did answer; the job must fail for the length of that answer.
    #[tokio::test]
    async fn a_retry_that_leaves_nothing_keeps_the_long_answer() {
        for second in ["Sorry, I cannot shorten it.", ""] {
            let agent = Agent::new()
                .turn(&[], &answer(LIMIT + 10))
                .turn(&[], second);
            let report = agent
                .run(check(InlineAnswerRule::Answer), 600)
                .await
                .expect("runs");
            assert_eq!(
                report.last_agent_message,
                Some(answer(LIMIT + 10)),
                "{second:?}"
            );
            assert_eq!(agent.prompts().len(), 2);
        }
    }

    #[tokio::test]
    async fn a_retry_that_breaks_off_keeps_the_long_answer_but_never_delivers_its_files() {
        let error = r#""error":{"code":-32000,"message":"model unavailable"}"#;
        let clean = Agent::new()
            .turn(&[], &answer(LIMIT + 10))
            .turn_with(&[], &answer(100), error);
        let report = clean
            .run(check(InlineAnswerRule::Answer), 600)
            .await
            .expect("the first turn completed");
        assert_eq!(report.last_agent_message, Some(answer(LIMIT + 10)));

        let wrote =
            Agent::new()
                .turn(&[], &answer(LIMIT + 10))
                .turn_with(&["ANSWER.md"], "", error);
        let failed = wrote
            .run(check(InlineAnswerRule::Answer), 600)
            .await
            .expect_err("a file of a broken turn may be half written");
        assert!(
            matches!(&failed, ExecError::Agent(text) if text.contains("model unavailable")),
            "{failed}"
        );
    }

    #[tokio::test]
    async fn the_agent_is_not_asked_when_asking_cannot_help() {
        let long = answer(LIMIT + 10);
        // The files are the delivery, whatever the message says.
        let files = Agent::new().turn(&["out.txt"], &long);
        // This job cannot settle inline.
        let git_only = Agent::new().turn(&[], &long);
        // Not marked, so it is not an answer.
        let unmarked = Agent::new().turn(&[], &"x".repeat(LIMIT + 10));
        let answer_rule = check(InlineAnswerRule::Answer);
        for (agent, check) in [
            (&files, answer_rule.clone()),
            (&git_only, None),
            (&unmarked, answer_rule),
        ] {
            let report = agent.run(check, 600).await.expect("runs");
            assert!(
                report
                    .last_agent_message
                    .is_some_and(|text| text.len() > LIMIT)
            );
            assert_eq!(agent.prompts().len(), 1);
        }
    }

    /// A private job with input files starts from a commit of those files and still settles inline.
    #[tokio::test]
    async fn input_files_are_not_taken_for_the_agents_work() {
        let agent = Agent::new()
            .turn(&[], &answer(LIMIT + 10))
            .turn(&[], &answer(100));
        std::fs::write(agent.workdir().join("input.txt"), "from the buyer").expect("input");
        let base = crate::seller_git::snapshot_delivery(
            &agent.workdir(),
            &identity(),
            None,
            "work",
            "inputs",
            &"a".repeat(64),
        )
        .expect("base");
        let check = InlineAnswerCheck {
            rule: InlineAnswerRule::Answer,
            base_oid: Some(base),
            message_cut_at: None,
        };
        let report = agent.run(Some(check), 600).await.expect("runs");
        assert_eq!(report.last_agent_message, Some(answer(100)));
    }

    #[tokio::test]
    async fn a_session_follow_up_is_asked_once_and_keeps_its_question_form() {
        let question = |bytes| {
            format!(
                "{}\n{}",
                crate::session::NEEDS_INPUT_MARKER,
                "q".repeat(bytes)
            )
        };
        let agent = Agent::new()
            .turn(&[], &question(LIMIT))
            .turn(&[], &question(50));
        let turn = agent
            .run_session(check(InlineAnswerRule::SessionFollowUp), 500)
            .await
            .expect("runs");
        assert_eq!(turn.report.last_agent_message, Some(question(50)));
        assert!(!turn.cancelled_for_wrap_up);
        let prompts = agent.prompts();
        assert_eq!(prompts.len(), 2);
        assert!(
            prompts[1].contains(crate::session::NEEDS_INPUT_MARKER),
            "{}",
            prompts[1]
        );
        assert!(
            !prompts[1].contains("file"),
            "a question is no file: {}",
            prompts[1]
        );
    }

    /// Without the question the job fails anyway, so little time is no reason not to ask. An agent
    /// that does not answer in time leaves the job where it was: failed for the first answer's size.
    #[tokio::test]
    async fn the_agent_is_asked_with_little_time_left_and_may_run_out_of_it() {
        let quick = Agent::new()
            .turn(&[], &answer(LIMIT + 10))
            .turn(&[], &answer(100));
        let report = quick
            .run(check(InlineAnswerRule::Answer), 20)
            .await
            .expect("runs");
        assert_eq!(report.last_agent_message, Some(answer(100)));

        let slow = Agent::new()
            .turn(&[], &answer(LIMIT + 10))
            .turn(&[], &answer(100));
        std::fs::write(slow.root.path().join("turn-2.sh"), "exec sleep 60\n").expect("turn");
        let started = std::time::Instant::now();
        let report = slow
            .run(check(InlineAnswerRule::Answer), 5)
            .await
            .expect("the first turn completed");
        assert_eq!(report.last_agent_message, Some(answer(LIMIT + 10)));
        assert_eq!(slow.prompts().len(), 2);
        assert!(started.elapsed() < Duration::from_secs(30));
    }

    #[test]
    fn the_size_is_the_one_the_delivery_is_refused_for() {
        let host = check(InlineAnswerRule::Answer).expect("check");
        let container = InlineAnswerCheck {
            message_cut_at: Some(crate::delivery_orchestrator::OUTCOME_TEXT_MAX_BYTES),
            ..host.clone()
        };
        assert_eq!(host.over_limit(&answer(LIMIT)), None);
        assert_eq!(container.over_limit(&answer(LIMIT)), None);
        assert_eq!(host.over_limit(&answer(LIMIT + 1)), Some(LIMIT + 1));
        assert_eq!(container.over_limit(&answer(LIMIT + 1)), Some(LIMIT + 1));
        // The container cuts the message, padding included; the host delivers this answer whole.
        let padded = format!("{MARKER}\n\n\n{}", "x".repeat(LIMIT - 1));
        assert_eq!(host.over_limit(&padded), None);
        assert_eq!(container.over_limit(&padded), Some(LIMIT + 1));
    }

    #[test]
    fn the_time_to_shorten_ends_at_the_deadline_or_the_wrap_up() {
        let at = |secs| std::time::UNIX_EPOCH + Duration::from_secs(secs);
        let left = |deadline, wrap_up: Option<u64>| {
            shorten_answer_time(deadline, wrap_up.map(at), at(1_000))
        };
        assert_eq!(left(1_300, None), Some(Duration::from_secs(300)));
        assert_eq!(left(1_300, Some(1_100)), Some(Duration::from_secs(100)));
        assert_eq!(left(1_300, Some(1_400)), Some(Duration::from_secs(300)));
        assert_eq!(left(1_001, None), Some(Duration::from_secs(1)));
        assert_eq!(left(1_000, None), None);
        assert_eq!(left(1_300, Some(1_000)), None);
        assert_eq!(left(900, None), None);
    }

    /// A retry that ran out of time over a half-written file ends the job as out of time, and
    /// `run_agent_with_retry` does not start the whole job again in the seconds that are left.
    #[tokio::test]
    async fn a_retry_that_runs_out_of_time_is_the_deadline_and_is_not_run_again() {
        let agent = Agent::new();
        let workdir = agent.workdir();
        let settle = || {
            let capture = std::cell::RefCell::new(crate::engine::AgentMessageCapture::default());
            let workdir = workdir.clone();
            async move {
                ShortenAnswer {
                    check: check(InlineAnswerRule::Answer),
                    capture: &capture,
                    workdir: &workdir,
                    timeout: job_deadline(600),
                    wrap_up_at: None,
                    too_long: Some(answer(LIMIT + 10)),
                }
                .last_message(crate::engine::FollowUpEnd::Failed {
                    timed_out: true,
                    detail: "timed out".into(),
                })
                .await
            }
        };
        assert_eq!(settle().await.expect("no files"), Some(answer(LIMIT + 10)));

        std::fs::write(workdir.join("ANSWER.md"), "half").expect("file");
        let runs = std::cell::Cell::new(0);
        let result = run_agent_with_retry(
            2_000,
            3,
            || 1_000,
            |_| {
                runs.set(runs.get() + 1);
                let settled = settle();
                async move { settled.await.map(|_| AgentRunReport::default()) }
            },
        )
        .await;
        assert!(matches!(result, Err(ExecError::DeadlineExceeded)));
        assert_eq!(runs.get(), 1);
    }
}
