//! Opt-in seller sandbox for signed Buzz messages. No buyer impersonation.
use super::*;
use crate::{
    direct_buzz::{join::private_file, ledger},
    engine::marked_inline_answer,
    seller_exec::{self, AgentRunTimeout, SandboxPolicy},
    seller_git::DeliveryAgentIdentity,
    seller_node::{
        run::connector_slots::{Lease, Slots},
        shutdown::DrainSignal,
    },
    seller_roster::LiveRoster,
};
use serde::{Deserialize, Serialize};
pub(in crate::direct_buzz) mod control;
mod thread;
pub use control::SandboxAction;
pub(in crate::direct_buzz) use control::configure;
use std::path::Path;
pub(super) use thread::reserved_thread;

const FILE: &str = "buzz-runtime.json";
const REFUSED: &str = "sandbox trial not authorized";
const LEGACY_TURNS: u32 = 3;
const LIMIT_SECS: u64 = 300;

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Grant {
    seller: String,
    community: String,
    relay_key: String,
    policy_version: String,
    channel: String,
    buyer: String,
    admin: String,
    trial: String,
    issued: u64,
    expires: u64,
    #[serde(default)]
    continuous: bool,
    #[serde(default)]
    members: bool,
    allow_free_sandbox_and_screening: bool,
    // Operator-approved metadata only. Never read a key or construct a policy from the grant.
    opencode_file_credential: Option<crate::home::FileCredential>,
    #[serde(skip)]
    bytes: Vec<u8>,
    #[serde(skip)]
    pilot: Option<Pilot>,
}

// A separate marker is the route latch. Removing just the grant must never
// reactivate the hook, even after a daemon restart.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Pilot {
    approval_sha256: String,
    grant_sha256: String,
    allow_owner_pilot: bool,
    #[serde(default)]
    thread_consent: bool,
    #[serde(default)]
    scoped: bool,
    #[serde(skip)]
    slot: String,
    #[serde(skip)]
    marker: Vec<u8>,
    #[serde(skip)]
    lease: Option<Arc<std::fs::File>>,
}

fn digest(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(bytes))
}

fn settings_name(slug: &str) -> Result<String> {
    identity::host(slug)?;
    Ok(format!("buzz-sandbox-{slug}.json"))
}

fn marker(slug: &str) -> Result<String> {
    identity::host(slug)?;
    Ok(format!("buzz-pilot-{slug}.json"))
}

pub(in crate::direct_buzz) fn selected(home: &Path, slug: &str) -> Result<bool> {
    match std::fs::symlink_metadata(home.join(marker(slug)?)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(_) => Err(REFUSED),
        Ok(_) => Ok(true),
    }
}

// Shared for existing hooks, exclusive for the owner pilot across reconnects.
// Use the validated community, not the grant or marker inode (both are replaceable).
fn lease(home: &Path, slug: &str, exclusive: bool) -> Result<std::fs::File> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    identity::host(slug)?;
    let f = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(home.join(format!("buzz-route-{slug}.lock")))
        .map_err(|_| REFUSED)?;
    let meta = f.metadata().map_err(|_| REFUSED)?;
    // SAFETY: geteuid has no arguments or preconditions.
    if !meta.is_file() || meta.mode() & 0o077 != 0 || meta.uid() != unsafe { libc::geteuid() } {
        return Err(REFUSED);
    }
    if exclusive {
        f.try_lock()
    } else {
        f.try_lock_shared()
    }
    .map_err(|_| REFUSED)?;
    Ok(f)
}

pub(super) fn hook_lease(home: &Path, slug: &str) -> Result<std::fs::File> {
    let f = lease(home, slug, false)?;
    if selected(home, slug)? {
        return Err(REFUSED);
    }
    Ok(f)
}

// Avoid sending delayed pilot envelopes through the hook after explicit rollback.
pub(super) fn envelope(text: &str) -> bool {
    let Some(rest) = [
        "job ",
        "enable free sandbox screening ",
        "consent free sandbox screening ",
    ]
    .iter()
    .find_map(|prefix| text.strip_prefix(prefix)) else {
        return false;
    };
    let mut fields = rest.split_ascii_whitespace();
    let hex = |s: &str, n| s.len() == n && s.bytes().all(|b| b.is_ascii_hexdigit());
    fields.next().is_some_and(|s| identity::host(s).is_ok())
        && fields.next().is_some_and(|s| hex(s, 32))
        && fields.next().is_some_and(|s| hex(s, 64))
}

impl Pilot {
    fn current(&self, home: &Path, slug: &str) -> bool {
        marker(slug)
            .and_then(|name| private_file(home, &name))
            .is_ok_and(|m| m == self.marker)
            && private_file(home, &self.slot).is_ok_and(|a| digest(&a) == self.approval_sha256)
    }
}

impl Grant {
    #[cfg(test)]
    pub(super) fn test_provider(&self) -> Option<&crate::home::FileCredential> {
        self.opencode_file_credential.as_ref()
    }

    fn audience(&self) -> &'static str {
        if self.members {
            "seller-approved stream members"
        } else {
            "owner only"
        }
    }

    fn valid(&self, t: u64) -> bool {
        self.allow_free_sandbox_and_screening
            && self.buyer != self.seller
            && self.admin != self.seller
            && self.issued <= t
            && (if self.continuous {
                self.expires == 0
            } else {
                !self.members && t < self.expires && self.expires - self.issued <= 3600
            })
            && self.trial.len() == 32
            && self.trial.bytes().all(|b| b.is_ascii_hexdigit())
            && [&self.seller, &self.buyer, &self.admin, &self.relay_key]
                .into_iter()
                .all(|s| PublicKey::from_hex(s).is_ok_and(|k| k.to_hex() == *s))
    }
    fn current(&self, home: &Path) -> bool {
        let name = if self.continuous {
            let Ok(name) = settings_name(&self.community) else {
                return false;
            };
            if !self
                .pilot
                .as_ref()
                .is_some_and(|p| p.scoped && p.thread_consent)
            {
                return false;
            }
            name
        } else {
            FILE.to_owned()
        };
        self.valid(now())
            && private_file(home, &name).is_ok_and(|v| v == self.bytes)
            && self
                .pilot
                .as_ref()
                .is_none_or(|p| p.current(home, &self.community))
    }
    async fn revoked(&self, home: &Path) {
        while self.current(home) {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
}

impl Seller {
    pub(in crate::direct_buzz) fn pin_pilot(
        mut self,
        slot: &str,
        approval: &[u8],
        owner: &str,
    ) -> Result<Self> {
        let g = self.trial.as_mut().ok_or(REFUSED)?;
        let bytes = private_file(&self.home, &marker(&g.community)?)?;
        let mut pin: Pilot = serde_json::from_slice(&bytes).map_err(|_| REFUSED)?;
        if pin.thread_consent != g.continuous
            || pin.scoped != g.continuous
            || !pin.allow_owner_pilot
            || g.admin != owner
            || g.buyer != owner
            || g.opencode_file_credential.is_none()
            || pin.approval_sha256 != digest(approval)
            || pin.grant_sha256 != digest(&g.bytes)
        {
            return Err(REFUSED);
        }
        pin.lease = Some(Arc::new(lease(&self.home, &g.community, true)?));
        pin.slot = slot.to_owned();
        pin.marker = bytes;
        g.pilot = Some(pin);
        self.check_pilot()?;
        Ok(self)
    }

    pub(in crate::direct_buzz) fn check_pilot(&self) -> Result<()> {
        self.trial
            .as_ref()
            .filter(|g| {
                g.pilot.is_some()
                    && self.hook.is_empty()
                    && !self.thread_memory
                    && g.current(&self.home)
            })
            .map(|_| ())
            .ok_or(REFUSED)
    }

    pub(in crate::direct_buzz) fn sandbox(
        home: &Path,
        seller: &str,
        community: &str,
        relay: &str,
        policy: &str,
        channel: &str,
        handle: &str,
    ) -> Result<Self> {
        let scoped = selected(home, community)?
            && serde_json::from_slice::<Pilot>(&private_file(home, &marker(community)?)?)
                .map_err(|_| REFUSED)?
                .scoped;
        let name = if scoped {
            settings_name(community)?
        } else {
            FILE.to_owned()
        };
        let bytes = private_file(home, &name)?;
        let mut g: Grant = serde_json::from_slice(&bytes).map_err(|_| REFUSED)?;
        if g.continuous != scoped
            || !g.valid(now())
            || g.seller != seller
            || g.community != community
            || g.relay_key != relay
            || g.policy_version != policy
            || g.channel != channel
            || channel.parse::<Uuid>().is_err()
        {
            return Err(REFUSED);
        }
        g.bytes = bytes;
        Ok(Self {
            gate: None,
            trial: Some(g),
            thread_memory: false,
            idle: Duration::ZERO,
            hook: vec![],
            home: home.into(),
            channel: channel.into(),
            handle: handle.into(),
        })
    }
}

#[async_trait::async_trait(?Send)]
pub(super) trait Backend {
    fn sessions(&self) -> crate::home::SessionsConfig;
    fn admits(&self, grant: &Grant) -> bool;
    fn acquire(&self, grant: &Grant) -> Option<Lease>;
    async fn run(&self, grant: &Grant, dir: &Path, task: &str) -> Option<String>;
}

pub(super) struct Live {
    slots: Slots,
    drain: DrainSignal,
    roster: Arc<LiveRoster>,
    config: Arc<crate::home::MaxplayerConfig>,
    seller: String,
}
impl Gate {
    pub(in crate::direct_buzz) fn with_runner(
        mut self,
        runner: &crate::seller_node::run::SellerNodeRunner,
    ) -> Self {
        self.backend = Some(Arc::new(Live {
            slots: Slots::for_runner(runner),
            drain: runner.drain_handle(),
            roster: Slots::roster(runner),
            config: self.config.clone(),
            seller: Slots::seller(runner),
        }));
        self
    }
}

// Existing no-file trials retain their built-in provider policy. File mode is exclusive:
// the runner must not silently add built-in provider variables or another proxy route.
fn approved_provider(
    files: &[crate::home::FileCredential],
    approved: Option<&crate::home::FileCredential>,
    ambient: impl Fn(&str) -> bool,
) -> bool {
    let ([file], Some(pin)) = (files, approved) else {
        return files.is_empty() && approved.is_none();
    };
    if file != pin
        || !file.legs.is_empty()
        || seller_exec::FORWARDED_AGENT_ENV
            .iter()
            .any(|name| ambient(name))
        || !file.env.starts_with(|c: char| c.is_ascii_uppercase())
        || !file
            .env
            .bytes()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == b'_')
        || !matches!(file.endpoint_args.as_slice(), [flag] if flag.starts_with("--")
            && flag.len() > 2 && flag[2..].bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-'))
    {
        return false;
    }
    // Require an HTTPS origin, not an arbitrary URL, userinfo, query or secondary leg.
    reqwest::Url::parse(&file.upstream).is_ok_and(|u| {
        u.scheme() == "https"
            && u.host_str().is_some()
            && file.upstream.strip_suffix('/').unwrap_or(&file.upstream)
                == u.origin().ascii_serialization()
    })
}

fn policy(
    cfg: &crate::home::MaxplayerConfig,
    buyer: &str,
    approved: Option<&crate::home::FileCredential>,
) -> Option<SandboxPolicy> {
    let seller = cfg.seller.as_ref()?;
    let sandbox = cfg.sandbox.as_ref()?;
    if !cfg.review.buzz_messages
        || !cfg.sessions.enabled()
        || cfg.sessions.lifetime_secs == 0
        || !seller.takes_no_payment
        || seller.rate_sats != 0
        || !(seller.accept_open_targeted
            || seller.accept_offers_only_from.iter().any(|s| s == buyer))
        || !seller.agents.iter().any(|s| s == "opencode")
        || cfg.agents.get("opencode").is_some_and(|a| a.hook.is_some())
        || sandbox.runtime.as_deref() != Some("runsc")
        || !sandbox.held_tools.is_empty()
        || !sandbox.mcp_tools.is_empty()
        || !approved_provider(&sandbox.file_credentials, approved, |name| {
            std::env::var_os(name).is_some()
        })
        || sandbox.codex_chatgpt.is_some()
        || !sandbox.forward_env.is_empty()
    {
        return None;
    }
    let p = SandboxPolicy::from_config(Some(sandbox)).ok()?;
    p.docker_image()?;
    let network = p.sandbox_network()?;
    // The network holder only opens the configured proxy range. Without it the
    // runner would fail after screening and reserving capacity for a file-backed job.
    if approved.is_some() {
        p.proxy_ports()?;
    }
    if matches!(network, "none" | "host" | "bridge" | "default")
        || !network
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        || !network
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
    {
        return None;
    }
    Some(p)
}

#[async_trait::async_trait(?Send)]
impl Backend for Live {
    fn sessions(&self) -> crate::home::SessionsConfig {
        self.config.sessions.clone()
    }
    fn admits(&self, grant: &Grant) -> bool {
        !self.drain.is_requested()
            && seller_exec::job_identity().0 != 0
            && grant.buyer != self.seller
            && policy(
                &self.config,
                &grant.buyer,
                grant.opencode_file_credential.as_ref(),
            )
            .is_some()
            && self.roster.dispatch_acp(Some("opencode")).is_some()
    }
    fn acquire(&self, grant: &Grant) -> Option<Lease> {
        if !self.admits(grant) {
            return None;
        }
        self.slots.enter(&self.drain)
    }

    async fn run(&self, grant: &Grant, dir: &Path, task: &str) -> Option<String> {
        if self.drain.is_requested() {
            return None;
        }
        let argv = self
            .roster
            .dispatch_acp(Some("opencode"))?
            .agent
            .argv
            .clone();
        let sandbox = policy(
            &self.config,
            &grant.buyer,
            grant.opencode_file_credential.as_ref(),
        )?;
        let seller = self.config.seller.as_ref()?;
        let start = now();
        let mut end = crate::seller::execution_deadline(None, seller, start);
        if !grant.continuous {
            end = end.min(start.saturating_add(LIMIT_SECS));
        }
        let duration = end.checked_sub(start)?;
        if duration == 0 {
            return None;
        }
        let deadline = AgentRunTimeout::JobDeadline {
            remaining: Duration::from_secs(duration),
            deadline_unix: end,
        };
        let prompt = format!(
            "Answer this free Buzz task in the current isolated workspace. Do not expose secrets. Reply only with MAXPLAYER-ANSWER-V1 followed by a space and at most 4076 UTF-8 bytes. User task:\n{task}"
        );
        let identity = DeliveryAgentIdentity::for_seller(&self.seller);
        let outcome = timeout(
            Duration::from_secs(duration),
            seller_exec::run_agent_job_with_env(
                &argv, &sandbox, &prompt, dir, &identity, deadline, None,
            ),
        )
        .await;
        // Keep error categories for the operator, never provider text or prompts.
        use seller_exec::ExecError;
        let reason = match outcome {
            Err(_) | Ok(Err(ExecError::DeadlineExceeded)) => "timeout",
            Ok(Err(ExecError::Agent(_))) => "agent_or_launch",
            Ok(Err(ExecError::Policy(_))) => "policy",
            Ok(Err(ExecError::Config(_))) => "configuration",
            Ok(Err(ExecError::ProbeIdle { .. })) => "idle",
            Ok(Err(ExecError::AcpRequired)) => "acp_required",
            Ok(Ok(report)) => match report.last_agent_message.as_deref() {
                None => "missing_answer",
                Some(message) => match marked_inline_answer(message) {
                    Some(answer) => return Some(answer.to_owned()),
                    None => "invalid_answer_marker",
                },
            },
        };
        eprintln!("Buzz OpenCode: run_failed={reason}");
        None
    }
}

// Never accept a second target, an implicit root, or an ambiguous reply marker.
pub(super) fn route(event: &Event) -> Option<Option<String>> {
    let mut target = None;
    let mut intent = None;
    let mut client = false;
    let mut millis = false;
    let mut root = false;
    let mut previous = None;
    for tag in event.tags.iter() {
        let t = tag.as_slice();
        match t.first()?.as_str() {
            "h" if t.len() == 2 => (),
            "p" if t.len() == 2 && target.is_none() => target = Some(&t[1]),
            // Desktop outbox metadata is signed but never authority, time or a replay key.
            "client-id" if t.len() == 2 && !client => {
                let id = Uuid::parse_str(&t[1]).ok()?;
                if id.get_version_num() != 4
                    || id.get_variant() != uuid::Variant::RFC4122
                    || id.to_string() != t[1]
                {
                    return None;
                }
                client = true;
            }
            "ms" if t.len() == 2 && !millis => {
                let value = t[1].parse::<u16>().ok()?;
                if value > 999 || value.to_string() != t[1] {
                    return None;
                }
                millis = true;
            }
            "buzz:invocation-intent" if t.len() == 3 && t[1] == "1" && intent.is_none() => {
                intent = Some(&t[2]);
            }
            "e" if t.len() == 4 && t[2].is_empty() => match t[3].as_str() {
                "root" if !root => root = true,
                "reply" if previous.is_none() => {
                    previous = Some(EventId::from_hex(&t[1]).ok()?.to_hex())
                }
                _ => return None,
            },
            "-" if t.len() == 1 => (),
            _ => return None,
        }
    }
    // A normal composer reply has just one e tag and often no p tag.
    // The stream parser has already verified any recipient and the signer.
    (client == millis
        && (!root || previous.is_some())
        && (target.is_some() || previous.is_some())
        && intent.is_none_or(|key| previous.is_some() && target == Some(key)))
    .then_some(previous)
}

async fn access<S: AsyncRead + AsyncWrite + Unpin>(s: &mut Session<S>, g: &Grant) -> Result<()> {
    let (_, roster) = timeout(WAIT, s.roster_for(&[&g.buyer, &g.admin]))
        .await
        .map_err(|_| DENIED)??;
    if !manages(&roster, PublicKey::from_hex(&g.admin).map_err(|_| DENIED)?) {
        return Err(DENIED);
    }
    Ok(())
}

async fn pump<S: AsyncRead + AsyncWrite + Unpin, T>(
    s: &mut Session<S>,
    work: impl std::future::Future<Output = T>,
) -> Result<T> {
    tokio::pin!(work);
    loop {
        tokio::select! {
            biased;
            result=&mut work=>return Ok(result),
            frame=receive_after_close(&mut s.ws,s.serial)=>s.enqueue(&frame?),
        }
    }
}

// A separate, live-only subscription avoids ingesting unrelated channel chat.
// Replace it only on a scope change; a relay filter never grants authority.
async fn sync_threads<S: AsyncRead + AsyncWrite + Unpin>(
    s: &mut Session<S>,
    active: BTreeSet<(String, EventId)>,
) -> Result<()> {
    let stream = s.stream.as_mut().ok_or(DENIED)?;
    if stream.threads == active {
        return Ok(());
    }
    let msg = if active.is_empty() {
        json!(["CLOSE", "threads"])
    } else {
        let authors: BTreeSet<_> = active.iter().map(|(a, _)| a).collect();
        let roots: Vec<_> = active.iter().map(|(_, id)| id.to_hex()).collect();
        json!(["REQ","threads",{"kinds":[9],"#h":[stream.channel.to_string()],
              "authors":authors,"#e":roots,"limit":0}])
    };
    send(&mut s.ws, msg).await?;
    stream.threads = active;
    Ok(())
}

struct Workspace {
    acknowledged: Option<String>,
    dir: seller_exec::EphemeralJob,
    scope: String,
    bytes: u64,
    // Bound context independently of session length. Never reopen on reconnect.
    history: Vec<(String, String)>,
    last: Instant,
}

impl Workspace {
    fn new(home: &Path, scope: String) -> Result<Self> {
        Ok(Self {
            scope,
            acknowledged: None,
            bytes: 0,
            history: Vec::new(),
            dir: seller_exec::EphemeralJob::create(home).map_err(|_| STORAGE)?,
            last: Instant::now(),
        })
    }
}

pub(super) async fn serve<S: AsyncRead + AsyncWrite + Unpin>(
    s: &mut Session<S>,
    seller: &Seller,
    g: &Grant,
    gate: &impl Screening,
    out: &mut dyn Write,
) -> Result<()> {
    let backend = gate.backend().ok_or(REFUSED)?;
    if g.seller != s.signer.public_key_hex()
        || g.relay_key != s.authority.to_hex()
        || !g.current(&seller.home)
        || !backend.admits(g)
        || !seller.hook.is_empty()
    {
        return Err(REFUSED);
    }
    tokio::select! {
        biased;
        _=g.revoked(&seller.home)=>Err(REFUSED),
        result=listen(s,seller,g,gate,backend,out)=>result,
    }
}

async fn listen<S: AsyncRead + AsyncWrite + Unpin>(
    s: &mut Session<S>,
    seller: &Seller,
    g: &Grant,
    gate: &impl Screening,
    backend: &dyn Backend,
    out: &mut dyn Write,
) -> Result<()> {
    access(s, g).await?;
    let mut db =
        Connection::open(seller.home.join("buzz-connector.sqlite3")).map_err(|_| STORAGE)?;
    db.busy_timeout(Duration::ZERO).map_err(|_| STORAGE)?;
    ledger::init(&db).map_err(|_| STORAGE)?;
    let mut claims =
        Connection::open(seller.home.join("buzz-claims.sqlite3")).map_err(|_| STORAGE)?;
    claims.busy_timeout(Duration::ZERO).map_err(|_| STORAGE)?;
    let nonce = nostr_sdk::prelude::Keys::generate().public_key().to_hex();
    let challenge = format!("{} {} {}", g.community, g.trial, nonce);
    let mut admin = false;
    let mut buyer = false;
    let sessions = backend.sessions();
    let idle = if g.continuous {
        sessions.lifetime_secs
    } else {
        900
    };
    let mut workspaces = std::collections::BTreeMap::<(String, EventId), Workspace>::new();
    let threaded = g.pilot.as_ref().is_some_and(|pin| pin.thread_consent);
    let mut waiting = std::collections::BTreeMap::<(String, EventId), thread::Pending>::new();
    if threaded {
        thread::init(&claims)?;
        let _ = writeln!(
            out,
            "Buzz OpenCode ready: {}, awaiting in-thread confirmation.",
            g.audience()
        );
    } else {
        let _ = writeln!(out, "Sandbox trial challenge (not active): {challenge}");
    }
    let signer = s.signer.clone();
    let fresh = |e: &Event| {
        now()
            .checked_sub(e.created_at.as_secs())
            .is_some_and(|age| age <= 120)
    };
    loop {
        workspaces.retain(|_, w| w.last.elapsed() < Duration::from_secs(idle));
        waiting.retain(|_, p| p.fresh());
        if threaded {
            sync_threads(
                s,
                waiting.keys().chain(workspaces.keys()).cloned().collect(),
            )
            .await?;
        }
        let Some((q, event)) = s.pending.pop_front() else {
            match timeout(
                Duration::from_secs(30),
                receive_after_close(&mut s.ws, s.serial),
            )
            .await
            {
                Ok(frame) => s.enqueue(&frame?),
                Err(_) => {
                    s.ws.send(Message::Ping(Default::default()))
                        .await
                        .map_err(|_| LOST)?
                }
            }
            continue;
        };
        let Some(previous) = route(&event) else {
            continue;
        };
        let author = event.pubkey.to_hex();
        let source = q.source.to_hex();
        if !fresh(&event) || !g.current(&seller.home) {
            continue;
        }
        let key = (author.clone(), q.root);
        let mut requested;
        let g = if threaded && g.members && author != g.buyer {
            if author == g.seller {
                continue;
            }
            requested = g.clone();
            requested.buyer.clone_from(&author);
            &requested
        } else {
            g
        };
        let (q, event, previous, task, claimed) = if threaded {
            if author != g.buyer || !backend.admits(g) {
                continue;
            }
            let mut pending = waiting.remove(&key);
            let request = thread::admit(
                s,
                seller,
                g,
                gate,
                &mut claims,
                &mut pending,
                workspaces.get(&key).and_then(|w| w.acknowledged.as_deref()),
                q,
                event,
                previous,
            )
            .await?;
            if let Some(p) = pending {
                waiting.insert(key.clone(), p);
            }
            let Some(request) = request else { continue };
            let task = request.question.prompt().to_owned();
            (
                request.question,
                request.event,
                request.previous,
                task,
                request.claimed,
            )
        } else {
            let command = q.prompt();
            if previous.is_none()
                && ((author == g.admin
                    && command == format!("enable free sandbox screening {challenge}"))
                    || (author == g.buyer
                        && command == format!("consent free sandbox screening {challenge}")))
            {
                if !reserve(&mut claims, &source, &author, now())? {
                    continue;
                }
                access(s, g).await?;
                if command.starts_with("enable ") {
                    admin = true;
                } else {
                    buyer = true;
                }
                if admin && buyer {
                    let _ = writeln!(out, "Sandbox trial authorized.");
                }
                continue;
            }
            if !admin || !buyer || author != g.buyer || !backend.admits(g) {
                continue;
            }
            let Some(task) = command
                .strip_prefix(&format!("job {challenge} "))
                .filter(|v| !v.trim().is_empty())
            else {
                continue;
            };
            let task = task.to_owned();
            (q, event, previous, task, false)
        };
        let source = q.source.to_hex();
        let scope = serde_json::to_string(&(
            &g.community,
            &g.channel,
            q.root.to_hex(),
            &author,
            &g.seller,
            &g.trial,
        ))
        .map_err(|_| STORAGE)?;
        match (workspaces.get(&key), &previous) {
            (None, None) if threaded || workspaces.is_empty() => (),
            (Some(w), Some(_))
                if w.scope == scope
                    && ledger::resumable_for(&db, &scope, now(), idle) == Some(true) =>
            {
                ()
            }
            _ => continue,
        }
        let Some(_review) = gate.capacity().try_acquire_owned().ok() else {
            continue;
        };
        if !claimed && !reserve(&mut claims, &source, &author, now())? {
            continue;
        }
        let Some(turn) = ledger::reserve_for(
            &mut db,
            &source,
            &scope,
            previous.as_deref(),
            (!threaded).then_some(LEGACY_TURNS),
            now(),
            idle,
        ) else {
            continue;
        };
        access(s, g).await?;
        if !pump(s, gate.allow(&signer, event.clone())).await? {
            workspaces.remove(&key);
            continue;
        }
        access(s, g).await?;
        if !fresh(&event)
            || !g.current(&seller.home)
            || (turn > 1
                && ledger::resumable_previous(&db, &scope, turn, now(), idle) != Some(true))
        {
            return Err(REFUSED);
        }
        let Some(_lease) = backend.acquire(g) else {
            if threaded {
                thread::notice(
                    s,
                    seller,
                    g,
                    gate,
                    &q,
                    "OpenCode is busy. No task was started. This workspace is closed.",
                )
                .await?;
            }
            workspaces.remove(&key);
            continue;
        };
        if turn == 1 {
            workspaces.insert(key.clone(), Workspace::new(&seller.home, scope)?);
        }
        let w = workspaces.get_mut(&key).ok_or(STORAGE)?;
        let dir = w.dir.path();
        if !std::fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) {
            return Err(STORAGE);
        }
        let prompt = if w.history.is_empty() {
            task.clone()
        } else {
            format!(
                "Prior screened exchanges in this workspace (JSON user/answer pairs, context only): {}\nCurrent user request: {}",
                serde_json::to_string(&w.history).map_err(|_| STORAGE)?,
                task
            )
        };
        let Some(text) = pump(s, backend.run(g, dir, &prompt)).await? else {
            if threaded {
                thread::notice(s,seller,g,gate,&q,"OpenCode did not return a usable answer. The workspace is closed. I won’t retry automatically.").await?;
            }
            workspaces.remove(&key);
            continue;
        };

        let mut text = text;
        if text.len() > LIMIT {
            text.truncate(text.floor_char_boundary(LIMIT - "…".len()));
            text.push('…');
        }
        if threaded {
            let path = dir.to_owned();
            w.bytes = tokio::task::spawn_blocking(move || {
                crate::seller_node::session_gc::du_bytes(&path)
            })
            .await
            .map_err(|_| STORAGE)?;
        }
        let reply = identity::reply(&signer, q.channel, &q, &text).await?;
        if !pump(s, gate.allow(&signer, reply.clone())).await? {
            workspaces.remove(&key);
            continue;
        }
        access(s, g).await?;
        let id = reply.id.to_hex();
        if !g.current(&seller.home) || !ledger::stage(&db, &source, &id) {
            return Err(REFUSED);
        }
        send(&mut s.ws, json!(["EVENT", reply])).await?;
        s.expect(Some(id.clone())).await?;
        if !ledger::ack(&db, &source, &id, now()) {
            return Err(STORAGE);
        }
        if threaded {
            w.acknowledged = Some(id);
            if w.history.len() >= 8 {
                w.history.remove(0);
            }
            w.history.push((task, text));
        }
        w.last = Instant::now();
        if !threaded && turn == LEGACY_TURNS {
            workspaces.remove(&key);
        }
        while workspaces
            .values()
            .fold(0u64, |sum, w| sum.saturating_add(w.bytes))
            > sessions.disk_budget()
        {
            let Some(oldest) = workspaces
                .iter()
                .min_by_key(|(_, w)| w.last)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            workspaces.remove(&oldest);
        }
        let _ = writeln!(out, "Sandbox turn {turn}: relay acknowledged reply.");
    }
}

#[test]
fn free_targeted_admission_requires_a_safe_seat() {
    let buyer = nostr_sdk::prelude::Keys::generate().public_key().to_hex();
    let cfg = crate::home::parse_config_toml(&format!(
        r#"
[review]
buzz_messages = true
[seller]
rate_sats = 0
takes_no_payment = true
git_remote = "origin"
agents = ["opencode"]
accept_offers_only_from = ["{buyer}"]
[sandbox]
mode = "docker"
runtime = "runsc"
image = "sandbox:lab"
network = "isolated-lab"
"#
    ))
    .unwrap();
    assert!(policy(&cfg, &buyer, None).is_some());
    let mut pinned = cfg.clone();
    let file = example_provider();
    pinned
        .sandbox
        .as_mut()
        .unwrap()
        .file_credentials
        .push(file.clone());
    assert!(policy(&pinned, &buyer, None).is_none());
    assert!(policy(&cfg, &buyer, Some(&file)).is_none());
    for ports in [None, Some("  "), Some("49300-49200")] {
        pinned.sandbox.as_mut().unwrap().proxy_port_range = ports.map(str::to_owned);
        assert!(policy(&pinned, &buyer, Some(&file)).is_none());
    }
    pinned.sandbox.as_mut().unwrap().proxy_port_range = Some("49200-49299".into());
    // Never mutate the test process environment: ambient credentials deliberately block this mode.
    let clean = seller_exec::FORWARDED_AGENT_ENV
        .iter()
        .all(|k| std::env::var_os(k).is_none());
    assert_eq!(policy(&pinned, &buyer, Some(&file)).is_some(), clean);
    assert!(policy(&pinned, "foreign", Some(&file)).is_none());
    pinned
        .sandbox
        .as_mut()
        .unwrap()
        .forward_env
        .push("OTHER_KEY".into());
    assert!(policy(&pinned, &buyer, Some(&file)).is_none());
    assert!(policy(&cfg, "foreign", None).is_none());
    macro_rules! reject {
        ($field:ident.$key:ident=$value:expr) => {{
            let mut c = cfg.clone();
            c.$field.as_mut().unwrap().$key = $value;
            assert!(policy(&c, &buyer, None).is_none());
        }};
    }
    reject!(seller.rate_sats = 1);
    reject!(seller.takes_no_payment = false);
    reject!(sandbox.network = Some("host".into()));
    reject!(sandbox.network = None);
    reject!(sandbox.runtime = Some("runc".into()));
    reject!(sandbox.forward_env = vec!["TEST".into()]);
    let mut c = cfg.clone();
    c.sandbox = None;
    assert!(policy(&c, &buyer, None).is_none());
    let mut c = cfg;
    c.review.buzz_messages = false;
    assert!(policy(&c, &buyer, None).is_none());
}

#[test]
fn file_credential_requires_an_exact_exclusive_provider_grant() {
    let file = example_provider();
    let allows =
        |files: &[crate::home::FileCredential], pin| approved_provider(files, pin, |_| false);
    let one = std::slice::from_ref(&file);
    assert!(allows(one, Some(&file)));
    assert!(!allows(one, None));
    assert!(!allows(&[], Some(&file)));
    assert!(!allows(&[file.clone(), file.clone()], Some(&file)));
    assert!(!approved_provider(one, Some(&file), |n| n == "OPENAI_API_KEY"));
    for (k, v) in [
        ("path", json!("/lab/other.json")),
        ("field", json!("refresh_token")),
        ("env", json!("OTHER_KEY")),
        ("upstream", json!("https://other.example")),
        ("endpoint_args", json!(["--other"])),
    ] {
        let mut changed = serde_json::to_value(&file).unwrap();
        changed[k] = v;
        let changed = serde_json::from_value(changed).unwrap();
        assert!(!approved_provider(one, Some(&changed), |_| false));
    }
    for (k, v) in [
        (
            "legs",
            json!([{"upstream":"https://other.example","endpoint_args":["--other"]}]),
        ),
        ("upstream", json!("http://provider.example")),
        ("upstream", json!("https://name@provider.example")),
        ("upstream", json!("https://provider.example/?q=1")),
        ("env", json!("NAME=value")),
        ("endpoint_args", json!(["--endpoint", "--extra"])),
    ] {
        let mut changed = serde_json::to_value(&file).unwrap();
        changed[k] = v;
        let changed = serde_json::from_value(changed).unwrap();
        assert!(!approved_provider(
            std::slice::from_ref(&changed),
            Some(&changed),
            |_| false
        ));
    }
}

#[cfg(test)]
pub(super) fn example_provider() -> crate::home::FileCredential {
    serde_json::from_value(json!({
        "path":"/lab/provider.json","field":"api_key","env":"LAB_KEY",
        "upstream":"https://provider.example","endpoint_args":["--endpoint"]
    }))
    .unwrap()
}

#[test]
fn pilot_excludes_other_listeners_and_reserves_only_trial_envelopes() {
    let home = tempfile::tempdir().unwrap();
    let hook = hook_lease(home.path(), "test").unwrap();
    assert!(lease(home.path(), "test", true).is_err());
    drop(hook);
    let pilot = lease(home.path(), "test", true).unwrap();
    assert!(hook_lease(home.path(), "test").is_err());
    assert!(hook_lease(home.path(), "other").is_ok());
    assert!(lease(home.path(), "test", true).is_err());
    drop(pilot);
    std::fs::write(home.path().join("buzz-pilot-test.json"), "invalid").unwrap();
    assert!(hook_lease(home.path(), "test").is_err());
    let challenge = format!("test {} {}", "ab".repeat(16), "cd".repeat(32));
    for prefix in [
        "job",
        "enable free sandbox screening",
        "consent free sandbox screening",
    ] {
        assert!(envelope(&format!("{prefix} {challenge}")));
    }
    assert!(envelope(&format!("job {challenge} build it")));
    assert!(!envelope("job search help"));
}
