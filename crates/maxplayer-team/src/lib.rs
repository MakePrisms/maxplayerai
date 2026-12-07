//! The `maxplayer-team` library behind `maxplayer team` and the team MCP tools
//! (docs/specs/maxplayer-team.md rev 2): a team is a Buzz private channel plus
//! one private repo; a follow is an owner's posts in an open channel. Every incoming message and
//! every pulled commit is screened by the content service before it is shown or merged. It makes
//! no model call and starts no harness.
use base64::Engine as _;
use maxplayer_core::home::MaxplayerConfig;
use maxplayer_core::registration::{RegistrationClient, RegistrationError};
use maxplayer_core::review::state::failure_state;
use maxplayer_core::review::team as review;
use maxplayer_core::review::Decision;
use nostr_sdk::nostr::nips::nip98::{HttpData, HttpMethod};
use nostr_sdk::pool::RelayNotification;
use nostr_sdk::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Untrusted text made safe for a terminal: control characters, line/paragraph separators and
/// bidi/zero-width format characters are escaped, everything else is shown as is.
pub fn display_text(text: &str) -> String {
    text.chars()
        .flat_map(|c| {
            if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') || visual_format(c) {
                c.escape_default().collect::<Vec<_>>()
            } else {
                vec![c]
            }
        })
        .collect()
}
/// Invisible format characters (Unicode `Cf`): bidi controls, zero-width characters, the soft
/// hyphen, invisible operators and the tag block.
fn visual_format(c: char) -> bool {
    matches!(c, '\u{ad}' | '\u{600}'..='\u{605}' | '\u{61c}' | '\u{6dd}' | '\u{70f}'
        | '\u{890}' | '\u{891}' | '\u{8e2}' | '\u{180e}' | '\u{200b}'..='\u{200f}'
        | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{206f}'
        | '\u{feff}' | '\u{fff9}'..='\u{fffb}' | '\u{110bd}' | '\u{110cd}'
        | '\u{13430}'..='\u{1343f}' | '\u{1bca0}'..='\u{1bca3}' | '\u{1d173}'..='\u{1d17a}'
        | '\u{e0000}'..='\u{e007f}')
}
/// JSON output with controls (serde escapes only those below U+0020, not DEL or C1), invisible
/// format characters and line/paragraph separators escaped as `\uXXXX` (a surrogate pair above
/// U+FFFF).
pub fn display_json(value: serde_json::Value) -> String {
    value
        .to_string()
        .chars()
        .map(|c| {
            if c.is_control() || visual_format(c) || matches!(c, '\u{2028}' | '\u{2029}') {
                c.encode_utf16(&mut [0; 2]).iter().map(|u| format!("\\u{u:04x}")).collect()
            } else {
                c.to_string()
            }
        })
        .collect()
}
/// A team message is 1–8000 characters.
pub fn validate_text(text: &str) -> Result<()> {
    if text.is_empty() || text.chars().count() > 8000 {
        return Err("message must contain 1–8000 characters".into());
    }
    Ok(())
}
pub const DEFAULT_RELAY: &str = "wss://relay.maxplayer.ai";
/// `about` marker of a team channel: `maxplayer-team/1 <creator hex>` (spec §3).
pub const MARKER: &str = "maxplayer-team/1";
/// First sync of a join or follow takes the newest messages only.
pub const FIRST_SYNC: usize = 50;
/// Team review requests per key per rolling window (spec §5 pacing).
pub const REVIEW_CAP: usize = 1000;
pub const REVIEW_WINDOW: u64 = 1800;
/// How long past a [`Home::sync_deadline`] the state lock is still waited for (so the inbox can
/// still be read and marked after a catch-up that ran to the deadline).
pub const LOCK_GRACE: Duration = Duration::from_secs(2);
/// The relay accepts event timestamps this far from its clock, so a catch-up re-reads this much
/// before its cursor (a message that arrives late with an older stamp is still fetched; repeats
/// are dropped by id).
pub const CLOCK_SKEW: u64 = 900;
/// `watch` waits this long for one verdict while it holds the state lock; a later verdict is
/// picked up by the retry (30 s).
pub const WATCH_REVIEW_WAIT: Duration = Duration::from_secs(5);
/// `watch` gives up on the state lock after this long and reconnects, instead of blocking its
/// thread for as long as another `maxplayer team` process holds the lock (one stuck while holding
/// it stopped the watch for good). The failure is logged and recorded in the watch status.
pub const WATCH_LOCK_WAIT: Duration = Duration::from_secs(30);
/// A relay client's shutdown is bounded: a half-open socket must not keep a watch from retrying.
const CLIENT_SHUTDOWN_WAIT: Duration = Duration::from_secs(2);
const LOCK_BUSY: &str =
    "team state is busy (another `maxplayer team` command, such as `watch`, holds it); retry shortly";
/// `watch` rewrites `team/watch-status.json` at least this often while it runs.
pub const WATCH_STATUS_REFRESH: Duration = Duration::from_secs(15);
/// A watch status not rewritten for longer than this reads as `unhealthy`: the process is alive
/// but its loop has stopped (six missed refreshes).
pub const WATCH_STATUS_STALE_SECS: u64 = 90;
/// Default follow on the default relay (spec §6): Team Maxplayer, posted by maxie-agent for now.
/// The channel must exist on the relay before a release ships this.
pub const TEAM_MAXPLAYER: (&str, &str) = (
    "93f1b02d-f8ac-4dea-aae0-576e6d9d5ee8",
    "5b298ab6c880322489d638b1923ebd299c98b50156f09681f17990edb7c8807e",
);

/// The service-wide team invite key (spec §12): `invite <team> --link` adds it to the team, and
/// the registration service, which holds its secret, adds whoever redeems a link. It is never a
/// person: clients drop its messages and leave it out of any member list ([`admit`]).
pub const INVITE_PUBKEY: &str = "632471e931d6d82aa4c0db89f7d97817ff020fe46d48cd30c93495b5d67b870c";

/// A test deployment whose registration service holds another invite key names its pubkey here.
/// Refused against relay.maxplayer.ai; a malformed value is an error, never ignored.
pub const INVITE_PUBKEY_ENV: &str = "MAXPLAYER_TEAM_INVITE_PUBKEY";

/// The invite key of a home ([`Home::invite_key`]): [`INVITE_PUBKEY_ENV`] when set and not
/// empty, else [`INVITE_PUBKEY`].
fn resolve_invite_key(var: Option<String>, relay: &str, registration_url: &str) -> Result<String> {
    let Some(key) = var.filter(|k| !k.is_empty()) else {
        return Ok(INVITE_PUBKEY.to_owned());
    };
    if !is_hex(&key, 32) {
        return Err(format!("{INVITE_PUBKEY_ENV} must be 64 lowercase hex characters").into());
    }
    // A URL with no readable host counts as production.
    let production = |url: &str| {
        Url::parse(url.trim())
            .ok()
            .and_then(|u| u.host_str().map(|h| h.trim_end_matches('.').eq_ignore_ascii_case("relay.maxplayer.ai")))
            .unwrap_or(true)
    };
    if production(relay) || production(registration_url) {
        return Err(format!("{INVITE_PUBKEY_ENV} is for test deployments; unset it to use relay.maxplayer.ai").into());
    }
    Ok(key)
}

/// The token of a join link: `https://<site>/join/<token>` (a trailing `/`, query or fragment is
/// ignored) or the bare token, 43 characters of base64url.
pub fn join_token(input: &str) -> Result<String> {
    let s = input.trim();
    let token = if s.contains("://") {
        let url = Url::parse(s).map_err(|_| "not a join link")?;
        let segments: Vec<&str> = url.path_segments().map(|p| p.filter(|s| !s.is_empty()).collect()).unwrap_or_default();
        match segments.as_slice() {
            [.., "join", token] => (*token).to_owned(),
            _ => return Err("not a join link: expected https://…/join/<token>".into()),
        }
    } else {
        s.to_owned()
    };
    if token.len() != 43 || !token.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
        return Err("not a join link or token: check that the whole link was copied".into());
    }
    Ok(token)
}

/// Canonical base URL of stateless open-channel follow links.
pub const FOLLOW_LINK_BASE: &str = "https://www.maxplayer.ai/follow";

/// Normalize an open-channel owner key: canonical 64-char lowercase hex (valid secp256k1 x-only
/// public key), or `npub1…`.
fn parse_owner_hex(owner: &str) -> Result<String> {
    let s = owner.trim();
    let pk = if is_hex(s, 32) {
        PublicKey::from_hex(s).ok()
    } else if s.starts_with("npub1") {
        PublicKey::from_bech32(s).ok()
    } else {
        None
    };
    if let Some(pk) = pk {
        if pk.xonly().is_ok() {
            return Ok(pk.to_hex());
        }
    }
    Err("owner must be a valid 64-character lowercase hex public key or npub".into())
}

/// Build the stateless follow link for an open channel (`https://www.maxplayer.ai/follow/<uuid>/<owner>`).
pub fn follow_link(channel: &str, owner: &str) -> Result<String> {
    review::repo_id(channel).ok_or("not a canonical lowercase channel UUID")?;
    let owner = parse_owner_hex(owner)?;
    Ok(format!("{FOLLOW_LINK_BASE}/{channel}/{owner}"))
}

/// Parse a follow link (`https://<site>/follow/<uuid>/<owner>`; optional single trailing `/`,
/// query or fragment ignored) into `(channel uuid, owner 64-char lowercase hex)`.
pub fn parse_follow_link(input: &str) -> Result<(String, String)> {
    let s = input.trim();
    let url = Url::parse(s).map_err(|_| "not a follow link: expected https://…/follow/<uuid>/<owner>")?;
    if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() {
        return Err("not a follow link: expected https://…/follow/<uuid>/<owner>".into());
    }
    let mut segments: Vec<&str> = url
        .path_segments()
        .map(Iterator::collect)
        .unwrap_or_default();
    if segments.last() == Some(&"") {
        segments.pop();
    }
    let (channel, owner) = match segments.as_slice() {
        ["follow", channel, owner] => (*channel, *owner),
        _ => return Err("not a follow link: expected https://…/follow/<uuid>/<owner>".into()),
    };
    review::repo_id(channel).ok_or("follow link has an invalid channel UUID")?;
    let owner = parse_owner_hex(owner).map_err(|_| "follow link has an invalid owner public key")?;
    Ok((channel.to_owned(), owner))
}

fn is_hex(s: &str, bytes: usize) -> bool {
    s.len() == bytes * 2 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
fn now() -> u64 {
    Timestamp::now().as_secs()
}
fn short(hex: &str) -> &str {
    &hex[..hex.len().min(8)]
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Team {
    pub name: String,
    pub channel: String,
    pub creator: String,
    /// `create --open`: an open feed channel; no repo, no invite/remove.
    #[serde(default)]
    pub open: bool,
    /// The team's own name on the relay (the name its creator gave it; the same for every member),
    /// as last read with `members` ([`team_name`]), or the name given at `create`. Unlike
    /// `name` it is not ours: shown only when it passes the account-label rule, never screened.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team_name: Option<String>,
}
impl Team {
    pub fn repo(&self) -> String {
        review::repo_id(&self.channel).expect("validated channel id")
    }
}
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Follow {
    pub channel: String,
    pub owner: String,
    /// Optional local label for this follow (chosen by the follower; never sent on the wire).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Retry {
    pub next: u64,
    pub delay: u64,
}
/// One stored message. Its signed verdict is kept and re-decided at read time, so a threshold or
/// reviewer-key change applies to old messages too.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Stored {
    pub channel: String,
    pub event: Event,
    #[serde(default)]
    pub verdict: Option<Event>,
    /// A final review error (permanent input error): never retried.
    #[serde(default)]
    pub error: Option<String>,
}

/// What [`Home::sync`] did: the teams it dropped because the relay says this key is no longer in
/// them, and the catch-up's result (channels with newly delivered messages).
pub struct Synced {
    pub removed: Vec<Team>,
    pub result: Result<usize>,
}

#[derive(Serialize, Deserialize, Default)]
pub struct State {
    #[serde(default)]
    pub teams: BTreeMap<String, Team>,
    /// `None` = never edited: the default follow applies.
    #[serde(default)]
    pub follows: Option<Vec<Follow>>,
    #[serde(default)]
    pub cursors: BTreeMap<String, u64>,
    /// Shown inbox lines: a delivered message id, or `<id>:<state>` for a withheld one.
    #[serde(default)]
    pub read: BTreeSet<String>,
    /// Messages withheld for availability, by id.
    #[serde(default)]
    pub retry: BTreeMap<String, Retry>,
    /// `accept-verdict`: subject event (message id or commit subject) -> accepted verdict id.
    #[serde(default)]
    pub accepted: BTreeMap<String, String>,
    /// Signed commit verdicts by subject event.
    #[serde(default)]
    pub commit_verdicts: BTreeMap<String, Event>,
    #[serde(default)]
    pub review_times: Vec<u64>,
}
impl State {
    /// Exact channel id, local name, or a unique channel prefix of at least 8 characters.
    pub fn resolve(&self, query: &str) -> Result<&Team> {
        if let Some(t) = self.teams.get(query) {
            return Ok(t);
        }
        let hits: Vec<_> = self
            .teams
            .values()
            .filter(|t| t.name == query || (query.len() >= 8 && t.channel.starts_with(query)))
            .collect();
        match hits.as_slice() {
            [one] => Ok(one),
            [] => Err(format!("no joined team named {}", display_text(query)).into()),
            _ => Err("several teams match; use the channel id".into()),
        }
    }
}

/// How a stored message reads under the current config.
#[derive(Debug, Clone, PartialEq)]
pub enum Status {
    Delivered,
    Withheld {
        state: String,
        unsafe_ppm: Option<u32>,
        verdict: Option<String>,
    },
}
fn withheld(state: &str) -> Status {
    Status::Withheld { state: state.into(), unsafe_ppm: None, verdict: None }
}

enum Outcome {
    Verdict(Option<Event>),
    Final(String),
    Retry,
    /// The reviewer's per-key admission limit (10 a minute).
    RateLimited,
}

/// Shape checks before anything is stored or reviewed (spec §5, §6): kind 9, valid signature,
/// one canonical `h` naming this channel, bounded text and size; a followed post must come from
/// its owner (checked here, not trusted to the relay filter).
/// `invite_key` is the home's [`Home::invite_key`]; [`INVITE_PUBKEY`] is dropped as well.
pub fn admit(event: &Event, channel: &str, owner: Option<&str>, invite_key: &str) -> std::result::Result<(), String> {
    // The invite key is in many teams and only ever adds members; it has nothing to say.
    if [INVITE_PUBKEY, invite_key].contains(&event.pubkey.to_hex().as_str()) {
        return Err("the invite key does not post".into());
    }
    if owner.is_some_and(|o| event.pubkey.to_hex() != o) {
        return Err("not the followed owner".into());
    }
    if Some(review::message_repo(event)?) != review::repo_id(channel) {
        return Err("wrong channel".into());
    }
    Ok(())
}

/// Parse a 39000 `about` marker strictly: exactly `maxplayer-team/1 <64 lowercase hex>`.
pub fn parse_marker(about: &str) -> Option<String> {
    let (m, creator) = about.split_once(' ')?;
    (m == MARKER && is_hex(creator, 32)).then(|| creator.to_owned())
}

struct Lock(#[allow(dead_code)] File);

/// What `maxplayer team watch` last wrote to `team/watch-status.json`, and how
/// [`Home::watch_status`] reads it back. Same fields as the chat watch's status.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchStatus {
    /// `healthy` | `starting` | `retrying` as written; `unhealthy` | `not_running` as judged.
    pub state: String,
    pub pid: u32,
    pub relay: String,
    /// When the watch last finished signing in, catching up and subscribing (it reconnects every
    /// five minutes, so a healthy watch moves this at least that often).
    pub last_healthy_at: Option<u64>,
    pub consecutive_failures: u32,
    pub last_error: Option<String>,
    /// When the watch last wrote the file ([`WATCH_STATUS_REFRESH`]).
    pub updated_at: u64,
}

impl WatchStatus {
    /// Healthy enough that a keep-alive routine should leave the watch alone.
    pub fn healthy(&self) -> bool {
        self.state == "healthy"
    }
}

/// The watch's single-instance lock and its status file, under `<home>/team/`.
const WATCH_LOCK_FILE: &str = "watch.lock";
const WATCH_STATUS_FILE: &str = "watch-status.json";

/// The last status a `watch` on the home at `root` wrote, judged now ([`judge_watch_status`]).
/// Offline and read-only: it opens no home, reads no key, creates nothing and contacts no relay, so
/// a mistyped `--home` reads as `not_running`. Symlinked directories and a status file that is not
/// a regular file are refused, and nothing is followed or blocked on.
pub fn read_watch_status(root: &Path) -> Result<WatchStatus> {
    let dir = root.join("team");
    for path in [root, dir.as_path()] {
        // Strip trailing separators / `.` lexically: `lstat` follows a symlink named `link/`.
        let path: PathBuf = path.components().collect();
        if fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err("home directories must not be symlinks".into());
        }
    }
    let open = |name: &str| {
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(dir.join(name))
    };
    let written = match open(WATCH_STATUS_FILE) {
        Ok(mut file) => {
            if !file.metadata()?.is_file() {
                return Err("the watch status must be a regular file".into());
            }
            let mut json = String::new();
            std::io::Read::read_to_string(&mut file, &mut json)?;
            Some(serde_json::from_str::<WatchStatus>(&json)?)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    // Running = some process holds the watch lock now. A brief shared probe: it conflicts only with
    // a watch's exclusive lock, never with another `watch-status`, and a watch starting in this
    // instant retries its own acquire.
    let running = match open(WATCH_LOCK_FILE) {
        Ok(file) => {
            // SAFETY: valid owned descriptor; a lock taken here is released when `file` drops.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } == 0 {
                false
            } else {
                let e = std::io::Error::last_os_error();
                if e.raw_os_error() != Some(libc::EWOULDBLOCK) {
                    return Err(e.into());
                }
                true
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => return Err(e.into()),
    };
    Ok(judge_watch_status(written, now(), running, pid_alive))
}

/// Judge a written watch status at `now`. No watch holding the watch lock (`running` false):
/// `not_running`. The lock held with no status yet, or a status written by another, gone process:
/// the new watch has not written yet, `starting`. Older than [`WATCH_STATUS_STALE_SECS`]: `unhealthy`
/// (alive but its loop stopped, e.g. stuck on a call). Otherwise the state as written.
pub fn judge_watch_status(
    written: Option<WatchStatus>,
    now: u64,
    running: bool,
    alive: impl Fn(u32) -> bool,
) -> WatchStatus {
    let not_running = |status: Option<WatchStatus>, why: &str| WatchStatus {
        state: "not_running".into(),
        last_error: Some(why.into()),
        ..status.unwrap_or(WatchStatus {
            state: String::new(),
            pid: 0,
            relay: String::new(),
            last_healthy_at: None,
            consecutive_failures: 0,
            last_error: None,
            updated_at: 0,
        })
    };
    if !running {
        return not_running(written, "no watch is running on this home (its lock is not held)");
    }
    let Some(mut status) = written else {
        return WatchStatus { state: "starting".into(), ..not_running(None, "the watch has not written its status yet") };
    };
    if !alive(status.pid) {
        status.state = "starting".into();
        status.last_error = Some(format!("status written by a previous watch process ({})", status.pid));
    } else if now.saturating_sub(status.updated_at) > WATCH_STATUS_STALE_SECS {
        status.state = "unhealthy".into();
        status.last_error = Some(format!(
            "status not updated for {}s (over {WATCH_STATUS_STALE_SECS}s): the watch process is alive but stopped",
            now.saturating_sub(status.updated_at)
        ));
    }
    status
}

/// Whether `pid` names a live process. EPERM (another user's process) counts as alive; a value that
/// does not fit `pid_t` (it would name a process group) does not.
fn pid_alive(pid: u32) -> bool {
    libc::pid_t::try_from(pid).is_ok_and(|pid| {
        // SAFETY: signal 0 only checks that the pid exists.
        pid > 0
            && (unsafe { libc::kill(pid, 0) } == 0
                || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM))
    })
}
fn private_file(path: &Path) -> std::io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
}

pub fn http_base(relay: &str) -> Result<String> {
    let relay = relay.trim().trim_end_matches('/');
    if let Some(rest) = relay.strip_prefix("wss://") {
        Ok(format!("https://{rest}"))
    } else if let Some(rest) = relay.strip_prefix("ws://") {
        Ok(format!("http://{rest}"))
    } else {
        Err("relay URL must start with wss:// or ws://".into())
    }
}

pub fn nip98(keys: &Keys, url: &str, method: HttpMethod) -> Result<String> {
    let event = EventBuilder::http_auth(HttpData::new(Url::parse(url)?, method))
        .tag(Tag::parse(["nonce", &Keys::generate().public_key().to_hex()])?)
        .sign_with_keys(keys)?;
    Ok(format!("Nostr {}", base64::engine::general_purpose::STANDARD.encode(event.as_json())))
}

/// A client shutdown bounded by [`CLIENT_SHUTDOWN_WAIT`]: a half-open socket must not hold a
/// caller (an MCP tool under its deadline) past it.
async fn close(client: Client) {
    let _ = tokio::time::timeout(CLIENT_SHUTDOWN_WAIT, client.shutdown()).await;
}

fn tag_value(event: &Event, name: &str) -> Option<String> {
    event
        .tags
        .iter()
        .find(|t| t.as_slice().first().map(String::as_str) == Some(name))
        .and_then(|t| t.as_slice().get(1).cloned())
}
fn messages(channel: &str) -> Filter {
    Filter::new()
        .kind(Kind::Custom(9))
        .custom_tag(SingleLetterTag::lowercase(Alphabet::H), channel)
}

/// Spawns `--notify <cmd>` with `MAXPLAYER_TEAM=<channel id>`; one child at a time, a burst
/// during a run becomes one pending wake-up.
pub struct Notifier {
    cmd: Vec<String>,
    child: Option<std::process::Child>,
    pending: Option<String>,
}
impl Notifier {
    pub fn new(cmd: Vec<String>) -> Self {
        Self { cmd, child: None, pending: None }
    }
    fn note(&mut self, team: String) {
        if !self.cmd.is_empty() {
            self.pending = Some(team);
        }
    }
    fn tick(&mut self) {
        if let Some(child) = self.child.as_mut() {
            if matches!(child.try_wait(), Ok(None)) {
                return;
            }
            self.child = None;
        }
        if let Some(team) = self.pending.take() {
            match Command::new(&self.cmd[0])
                .args(&self.cmd[1..])
                .env("MAXPLAYER_TEAM", team)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
            {
                Ok(child) => self.child = Some(child),
                Err(_) => maxplayer_core::opline!("notify failed; messages remain in inbox"),
            }
        }
    }
}

/// The relay's member list of a channel (NIP-29 kind 39002), signed by the relay itself.
pub const MEMBER_LIST_KIND: u16 = 39002;
/// The relay's channel metadata (NIP-29 kind 39000), signed by the relay itself.
pub const CHANNEL_METADATA_KIND: u16 = 39000;
/// The relay's membership notices (Buzz kinds 44100 added, 44101 removed): signed by the relay
/// key, `p` = the member, `h` = the channel, readable only by that member. Buzz sends a removal to
/// a removed member and to every member of a channel its owner deletes (kind 9008).
pub const MEMBER_ADDED_NOTICE_KIND: u16 = 44100;
pub const MEMBER_REMOVED_NOTICE_KIND: u16 = 44101;
/// Most membership notices read per check, newest first.
const MEMBER_NOTICES_READ: usize = 1000;
/// The add/remove kinds read to date the members' joins: put user, remove user, create group (the
/// creator's add) and leave (a self-removal Buzz handles like a self-9001).
pub const MEMBER_EVENT_KINDS: [u16; 4] = [9000, 9001, 9007, 9022];
/// One page of add/remove events: Buzz serves at most 1,000 events per request, newest first.
pub const MEMBER_EVENTS_PAGE: usize = 1000;
/// Most pages of add/remove events read (older events are not dated).
pub const MEMBER_EVENT_PAGES: usize = 10;
/// Most authors per kind-0 request (one profile each).
const PROFILE_AUTHORS_PER_READ: usize = 500;

/// A team's member list as `members` reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Roster {
    pub members: Vec<Member>,
    /// Add times or names were not all read (the time budget ran out, a read failed, or the add
    /// history is longer than [`MEMBER_EVENT_PAGES`] pages): the missing ones are unset, and from a
    /// partly read history only the times it proves are set ([`join_times_since`]).
    pub incomplete: bool,
    /// The team's own name from the relay's channel metadata ([`team_name`]); when the relay
    /// returned none, the one stored at the last read. `None` when there is no plain name.
    pub team_name: Option<String>,
}

/// One member of a team (`members`, `team_members`), as the relay lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Member {
    /// Hex public key.
    pub pubkey: String,
    /// The member's own profile name (kind 0 `name`; a linked key publishes its account label
    /// there), only when it passes the account-label rule ([`profile_names`]). Chosen by the
    /// member: a label, not proof of who it is.
    pub name: Option<String>,
    /// The relay's role for the key: `owner`, `admin` or `member` (another role the relay
    /// may name is shown as given when it is plain lowercase).
    pub role: String,
    /// When the add that let this key in was signed (kind 9000, or the creator's 9007), Unix
    /// seconds; `None` when the relay returned no such event.
    pub joined_at: Option<u64>,
    /// This home's key.
    pub you: bool,
    /// The service's invite key ([`INVITE_PUBKEY`]): in the team while join links are live; not
    /// a person.
    pub invite_key: bool,
}

/// Most bytes of a kind-0 content read for its name; a larger one is not parsed.
const PROFILE_MAX_BYTES: usize = 64 * 1024;

/// True when `a` replaces `b` as the newer version of a replaceable event: later
/// `created_at`, and on a tie the lower event id (NIP-01).
fn newer(a: &Event, b: &Event) -> bool {
    (a.created_at, std::cmp::Reverse(a.id.to_hex())) > (b.created_at, std::cmp::Reverse(b.id.to_hex()))
}

/// Each key's profile name from its newest kind 0 among `events`: the `name` field, else
/// `display_name`, shown only when it passes the account-label rule (1-64 ASCII letters, digits,
/// spaces, '.', '_' or '-'; `maxplayer_core::registration::normalize_label`). Names are not
/// screened like messages, so anything else (other scripts, punctuation, long text) is dropped
/// rather than shown. A newest profile with no usable name clears an older one.
pub fn profile_names(events: &[Event]) -> BTreeMap<String, String> {
    let mut newest: BTreeMap<String, &Event> = BTreeMap::new();
    for e in events.iter().filter(|e| e.kind == Kind::Metadata) {
        let slot = newest.entry(e.pubkey.to_hex()).or_insert(e);
        if newer(e, slot) {
            *slot = e;
        }
    }
    newest
        .into_iter()
        .filter_map(|(key, e)| {
            if e.content.len() > PROFILE_MAX_BYTES {
                return None;
            }
            let v: serde_json::Value = serde_json::from_str(&e.content).ok()?;
            let name = ["name", "display_name"]
                .iter()
                .find_map(|f| v.get(*f).and_then(serde_json::Value::as_str).and_then(maxplayer_core::registration::normalize_label))?;
            Some((key, name))
        })
        .collect()
}

/// A team's own name: the `name` tag of the newest channel metadata (NIP-29 kind 39000) of
/// `channel` signed by `relay_pubkey` (hex). The relay copies it from the creator's 9007 (or a
/// later metadata edit), so it is the creator's words: kept only when it passes the account-label
/// rule (as [`profile_names`]), else `Some(None)`. `None` when there is no such metadata. Each
/// event's signature is checked here.
pub fn team_name(events: &[Event], relay_pubkey: &str, channel: &str) -> Option<Option<String>> {
    let newest = events
        .iter()
        .filter(|e| {
            e.kind.as_u16() == CHANNEL_METADATA_KIND
                && e.pubkey.to_hex() == relay_pubkey
                && e.tags.identifier() == Some(channel)
                && e.verify().is_ok()
        })
        .fold(None::<&Event>, |best, e| match best {
            Some(b) if !newer(e, b) => Some(b),
            _ => Some(e),
        })?;
    Some(tag_value(newest, "name").as_deref().and_then(maxplayer_core::registration::normalize_label))
}

/// A role as the relay names it, when it is plain lowercase text (at most 16 of `a-z` or `_`).
fn plain_role(role: &str) -> bool {
    !role.is_empty() && role.len() <= 16 && role.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
}

/// The newest member list of `channel` signed by `relay_pubkey` (hex): `(pubkey, role)` in the
/// relay's order (join order), one row per key. `None` when there is none. A `p` tag is
/// `["p", <hex>, <relay url>, <role>]`; a role that is missing or not plain reads as `member`.
/// Each event's signature is checked here too, not only by the client that fetched it.
pub fn member_list(events: &[Event], relay_pubkey: &str, channel: &str) -> Option<Vec<(String, String)>> {
    let newest = events
        .iter()
        .filter(|e| {
            e.kind.as_u16() == MEMBER_LIST_KIND
                && e.pubkey.to_hex() == relay_pubkey
                && e.tags.identifier() == Some(channel)
                && e.verify().is_ok()
        })
        .fold(None::<&Event>, |best, e| match best {
            Some(b) if !newer(e, b) => Some(b),
            _ => Some(e),
        })?;
    let mut seen = BTreeSet::new();
    Some(
        newest
            .tags
            .iter()
            .filter_map(|t| {
                let s = t.as_slice();
                let key = s.get(1).filter(|k| s[0] == "p" && is_hex(k, 32))?;
                if !seen.insert(key.clone()) {
                    return None;
                }
                let role = s.get(3).filter(|r| plain_role(r)).cloned().unwrap_or_else(|| "member".into());
                Some((key.clone(), role))
            })
            .collect(),
    )
}

/// The channel of an add/remove event as Buzz reads it (`extract_h_tag_channel`): the first `h`
/// tag whose value parses as a UUID.
/// The channels whose newest membership notice naming `me` and signed by `relay_pubkey` (hex) is a
/// removal: the relay says `me` is no longer in them (the team was deleted, or `me` was removed).
/// A notice any other key signed is ignored, so no one else can make a client drop a team; an add
/// in the same second as a removal keeps the team.
pub fn removed_channels(events: &[Event], relay_pubkey: &str, me: &str) -> BTreeSet<String> {
    let mut newest: BTreeMap<String, (Timestamp, bool)> = BTreeMap::new();
    for e in events {
        let removed = match e.kind {
            Kind::Custom(MEMBER_REMOVED_NOTICE_KIND) => true,
            Kind::Custom(MEMBER_ADDED_NOTICE_KIND) => false,
            _ => continue,
        };
        let names_me = e.tags.iter().any(|t| t.as_slice().first().map(String::as_str) == Some("p") && t.as_slice().get(1).map(String::as_str) == Some(me));
        if e.pubkey.to_hex() != relay_pubkey || !names_me {
            continue;
        }
        let Some(channel) = tag_value(e, "h") else { continue };
        let entry = newest.entry(channel).or_insert((e.created_at, removed));
        if e.created_at > entry.0 || (e.created_at == entry.0 && !removed) {
            *entry = (e.created_at, removed);
        }
    }
    newest.into_iter().filter(|(_, (_, removed))| *removed).map(|(channel, _)| channel).collect()
}
/// The line that tells the reader a team left their list because the relay says they are no
/// longer in it ([`Home::drop_removed`]).
pub fn removed_note(team: &Team) -> String {
    format!(
        "{} ({}) is no longer in your team list: the relay says you are not in this team any more (it was deleted, or you were removed)",
        display_text(&team.name),
        team.channel
    )
}

fn event_channel(e: &Event) -> Option<uuid::Uuid> {
    e.tags.iter().find_map(|t| {
        let s = t.as_slice();
        if s.first().map(String::as_str) != Some("h") {
            return None;
        }
        s.get(1)?.parse::<uuid::Uuid>().ok()
    })
}

/// The key an add/remove names as Buzz reads it (`extract_p_tag`): the first `p` tag holding 32
/// bytes of hex. Later `p` tags are ignored by the relay, so they are ignored here too: a member
/// who leaves with extra `p` tags removes only itself.
fn named_key(e: &Event) -> Option<String> {
    e.tags.iter().find_map(|t| {
        let s = t.as_slice();
        if s.first().map(String::as_str) != Some("p") {
            return None;
        }
        s.get(1).filter(|k| k.len() == 64 && k.bytes().all(|b| b.is_ascii_hexdigit())).map(|k| k.to_ascii_lowercase())
    })
}

/// The add history read so far when a page could not be read (`why`): the pages already read,
/// marked partial, or the failure when there are none.
fn pages_read(seen: BTreeMap<EventId, Event>, why: String) -> Result<(Vec<Event>, bool)> {
    if seen.is_empty() {
        return Err(why.into());
    }
    Ok((seen.into_values().collect(), false))
}

/// When each key's current membership began, from the channel's add/remove events
/// ([`MEMBER_EVENT_KINDS`]; the channel is read as Buzz reads it, see [`event_channel`]):
/// adds are a 9000 naming the key ([`named_key`]) and the creator's 9007; removals are a 9001
/// naming it and its own 9022 leave. The time is the earliest add after the key's latest removal;
/// with none, an add in the removal's second; with none either, its latest add. Callers ask only
/// for keys the relay lists now, so such a key was re-added by a signer whose clock runs behind the
/// remover's. Times are the signers' own `created_at`: Buzz accepts events up to 15 minutes from
/// its clock, so a member can make its own add read up to 15 minutes early.
pub fn join_times(events: &[Event], channel: &str) -> BTreeMap<String, u64> {
    times_from(events, channel, None)
}

/// [`join_times`] for the newest part of the history only: `events` hold every event signed
/// after `oldest` (the oldest second read; that second itself may be cut), and nothing older. Only
/// times those events prove are given: a key whose latest removal is after `oldest` and that was
/// added in or after that removal's second. Any other key may have an unread earlier add (a
/// duplicate or role-change 9000 read alone would date it too late) or an unread removal, so it
/// gets none.
pub fn join_times_since(events: &[Event], channel: &str, oldest: u64) -> BTreeMap<String, u64> {
    times_from(events, channel, Some(oldest))
}

/// Add times from what [`Home::member_events`] read (`None`: nothing), and whether they are
/// incomplete: the whole history gives [`join_times`], a partial one only the times it proves.
fn add_times(read: Option<(Vec<Event>, bool)>, channel: &str) -> (BTreeMap<String, u64>, bool) {
    match read {
        Some((events, true)) => (join_times(&events, channel), false),
        Some((events, false)) => {
            let oldest = events.iter().map(|e| e.created_at.as_secs()).min().unwrap_or(u64::MAX);
            (join_times_since(&events, channel, oldest), true)
        }
        None => (BTreeMap::new(), true),
    }
}

fn times_from(events: &[Event], channel: &str, oldest: Option<u64>) -> BTreeMap<String, u64> {
    let Ok(want) = channel.parse::<uuid::Uuid>() else {
        return BTreeMap::new();
    };
    let mut adds: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    let mut removed: BTreeMap<String, u64> = BTreeMap::new();
    for e in events.iter().filter(|e| event_channel(e) == Some(want)) {
        let at = e.created_at.as_secs();
        let (key, add) = match e.kind.as_u16() {
            9000 => (named_key(e), true),
            9007 => (Some(e.pubkey.to_hex()), true),
            9001 => (named_key(e), false),
            9022 => (Some(e.pubkey.to_hex()), false),
            _ => continue,
        };
        let Some(key) = key else { continue };
        if add {
            adds.entry(key).or_default().push(at);
        } else {
            let r = removed.entry(key).or_insert(at);
            *r = (*r).max(at);
        }
    }
    adds.into_iter()
        .filter_map(|(key, ats)| {
            let at = match (removed.get(&key).copied(), oldest) {
                (None, Some(_)) => None,
                (Some(r), Some(oldest)) if r <= oldest => None,
                (Some(r), Some(_)) => ats.iter().filter(|a| **a > r).min().or_else(|| ats.iter().find(|a| **a == r)).copied(),
                (None, None) => ats.iter().min().copied(),
                (Some(r), None) => ats
                    .iter()
                    .filter(|a| **a > r)
                    .min()
                    .or_else(|| ats.iter().find(|a| **a == r))
                    .or_else(|| ats.iter().max())
                    .copied(),
            };
            at.map(|at| (key, at))
        })
        .collect()
}

pub struct Home {
    pub root: PathBuf,
    pub keys: Keys,
    pub relay: String,
    pub config: MaxplayerConfig,
    /// When set, a catch-up stops at the next message boundary once this passes, and a review
    /// still waiting at that point counts as unavailable (retried with back-off, state saved).
    /// `maxplayer mcp`'s `team_inbox` sets it so a slow reviewer cannot run past the tool deadline
    /// and mark messages read that the caller never received. `None` (the CLI) waits.
    pub sync_deadline: Option<std::time::Instant>,
    /// Longest wait for one verdict (`watch`: [`WATCH_REVIEW_WAIT`]); a review still waiting
    /// counts as unavailable and is retried.
    pub review_wait: Option<Duration>,
    /// Longest wait for the state lock when there is no [`Home::sync_deadline`] (`watch`:
    /// [`WATCH_LOCK_WAIT`]). `None` (the CLI) waits for as long as the lock is held.
    pub lock_wait: Option<Duration>,
    /// The team invite key: [`INVITE_PUBKEY`], or a test deployment's [`INVITE_PUBKEY_ENV`],
    /// resolved once by [`Home::open`].
    pub invite_key: String,
}

impl Home {
    /// The maxplayer home (created on first use, exactly as every other `maxplayer` command does):
    /// its key and its config (review settings).
    pub fn open(root: impl AsRef<Path>, relay: &str) -> Result<Self> {
        let root = root.as_ref().to_path_buf();
        if fs::symlink_metadata(&root).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err("home directories must not be symlinks".into());
        }
        let home = maxplayer_core::home::bootstrap(&root).map_err(|e| e.to_string())?;
        let secret = maxplayer_core::home::read_secret_key_hex(&home).map_err(|e| e.to_string())?;
        let keys = Keys::parse(&secret).map_err(|_| "invalid home key")?;
        let config = home.config;
        let dir = root.join("team");
        if fs::symlink_metadata(&dir).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err("home directories must not be symlinks".into());
        }
        fs::DirBuilder::new().recursive(true).mode(0o700).create(dir.join("quarantine"))?;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        http_base(relay)?;
        let var = std::env::var_os(INVITE_PUBKEY_ENV).map(|v| v.to_string_lossy().into_owned());
        let invite_key = resolve_invite_key(var, relay, &config.registration_url)?;
        Ok(Self {
            root,
            keys,
            relay: relay.to_owned(),
            config,
            sync_deadline: None,
            review_wait: None,
            lock_wait: None,
            invite_key,
        })
    }
    /// One relay read: 10 s, or what is left before [`Home::sync_deadline`] (at least 100 ms).
    fn read_wait(&self) -> Duration {
        match self.sync_deadline {
            None => Duration::from_secs(10),
            Some(d) => d.saturating_duration_since(std::time::Instant::now()).clamp(Duration::from_millis(100), Duration::from_secs(10)),
        }
    }
    fn past_deadline(&self) -> bool {
        self.sync_deadline.is_some_and(|d| std::time::Instant::now() >= d)
    }

    /// `list --json` (and the `team_list` MCP tool): joined teams and follows.
    pub fn list_json(&self) -> Result<serde_json::Value> {
        let state = self.load()?;
        let follows = self.follows(&state);
        Ok(serde_json::json!({"teams": state.teams, "follows": follows}))
    }
    /// `invites --json` (and `team_invites`): `[{channel, creator}]`.
    pub fn invites_json(invites: &[(String, String)]) -> serde_json::Value {
        invites.iter().map(|(c, o)| serde_json::json!({"channel": c, "creator": o})).collect()
    }
    /// A team (`team_join`, `team_create`, `team_invite`): `{name, channel, creator, open, repo}`;
    /// an open channel has `follow_link` instead of `repo`. The stored `team_name` is left out: it
    /// is the creator's unscreened text, shown only where a result says so (`members_json`,
    /// `list_json`).
    pub fn team_json(&self, team: &Team) -> Result<serde_json::Value> {
        let mut v = serde_json::to_value(team)?;
        if let Some(map) = v.as_object_mut() {
            map.remove("team_name");
        }
        if team.open {
            v["follow_link"] = follow_link(&team.channel, &team.creator)?.into();
        } else {
            v["repo"] = self.repo_url(team)?.into();
        }
        Ok(v)
    }
    /// A follow (`team_follow`): `{channel, owner, owner_npub, link}` plus `name` when a local
    /// label was set.
    pub fn follow_json(follow: &Follow) -> Result<serde_json::Value> {
        let mut v = serde_json::to_value(follow)?;
        v["owner_npub"] = PublicKey::from_hex(&follow.owner)?.to_bech32()?.into();
        v["link"] = follow_link(&follow.channel, &follow.owner)?.into();
        Ok(v)
    }
    /// `members --json` (and `team_members`): `{team, label, team_name, members: [{name, pubkey,
    /// npub, role, joined_at, you, invite_key}]}`; `team_name` (the team's own name on the relay)
    /// and a member's `name` are null when there is no usable one, and `incomplete: true` is added
    /// when add times or names were not all read.
    pub fn members_json(&self, team: &Team, roster: &Roster) -> Result<serde_json::Value> {
        let rows = roster
            .members
            .iter()
            .map(|m| {
                let mut v = serde_json::to_value(m)?;
                v["npub"] = PublicKey::from_hex(&m.pubkey)?.to_bech32()?.into();
                Ok(v)
            })
            .collect::<Result<Vec<_>>>()?;
        let mut v = serde_json::json!({"team": team.channel, "label": team.name, "team_name": roster.team_name, "members": rows});
        if roster.incomplete {
            v["incomplete"] = true.into();
        }
        Ok(v)
    }
    /// `inbox --json` / `log --json` rows (and `team_inbox`). Only the local label, the author key
    /// and the text of a message that passed review; never channel names, about text or tags.
    /// `kind` is `"broadcast"` for followed Broadcasts and owned open Broadcasts, `"team"` for private teams.
    pub fn entries_json(&self, rows: &[(Stored, Status)]) -> Result<serde_json::Value> {
        let state = self.load()?;
        Ok(rows
            .iter()
            .map(|(s, st)| {
                let kind = match state.teams.get(&s.channel) {
                    Some(t) if !t.open => "team",
                    _ => "broadcast",
                };
                let mut v = serde_json::json!({"team": s.channel, "kind": kind, "label": self.label(&state, &s.channel),
                    "id": s.event.id.to_hex(), "from": s.event.pubkey.to_hex(), "at": s.event.created_at.as_secs()});
                match st {
                    Status::Delivered => v["text"] = s.event.content.clone().into(),
                    Status::Withheld { state, unsafe_ppm, verdict } => {
                        v["withheld"] = state.clone().into();
                        v["unsafe_ppm"] = serde_json::json!(unsafe_ppm);
                        v["threshold_ppm"] = self.config.review.reject_at_or_above_ppm.into();
                        v["verdict"] = serde_json::json!(verdict);
                    }
                }
                v
            })
            .collect())
    }
    pub fn me(&self) -> String {
        self.keys.public_key().to_hex()
    }
    fn path(&self, name: &str) -> PathBuf {
        self.root.join("team").join(name)
    }
    /// The state lock if it is free now, without waiting.
    fn try_lock(&self) -> Option<Lock> {
        let file = private_file(&self.path("state.lock")).ok()?;
        // SAFETY: valid owned descriptor; flock changes only its advisory lock.
        (unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0).then_some(Lock(file))
    }
    /// The state lock. With a [`Home::sync_deadline`] it is polled, and given up
    /// [`LOCK_GRACE`] after the deadline, instead of blocking the thread behind a `watch` that
    /// holds it through a slow review. Without one, [`Home::lock_wait`] bounds the wait the same
    /// way (`watch`), so another process holding the lock cannot stop the watch for good.
    fn lock(&self) -> Result<Lock> {
        let file = private_file(&self.path("state.lock"))?;
        let give_up = self.lock_give_up();
        loop {
            let flags = if give_up.is_some() { libc::LOCK_EX | libc::LOCK_NB } else { libc::LOCK_EX };
            // SAFETY: valid owned descriptor; flock changes only its advisory lock.
            if unsafe { libc::flock(file.as_raw_fd(), flags) } == 0 {
                return Ok(Lock(file));
            }
            let e = std::io::Error::last_os_error();
            match give_up {
                Some(at) if e.raw_os_error() == Some(libc::EWOULDBLOCK) => {
                    if std::time::Instant::now() >= at {
                        return Err(LOCK_BUSY.into());
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                _ => return Err(e.into()),
            }
        }
    }
    fn lock_give_up(&self) -> Option<std::time::Instant> {
        self.sync_deadline
            .map(|d| d + LOCK_GRACE)
            .or_else(|| self.lock_wait.map(|w| std::time::Instant::now() + w))
    }
    /// [`Home::lock`] for async callers (`watch`): polled with a Tokio sleep, so waiting for the
    /// lock never blocks the runtime thread (the relay connection keeps being served), and given up
    /// at the same point as [`Home::lock`].
    async fn lock_async(&self) -> Result<Lock> {
        let file = private_file(&self.path("state.lock"))?;
        let give_up = self.lock_give_up();
        loop {
            // SAFETY: valid owned descriptor; flock changes only its advisory lock.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                return Ok(Lock(file));
            }
            let e = std::io::Error::last_os_error();
            if e.raw_os_error() != Some(libc::EWOULDBLOCK) {
                return Err(e.into());
            }
            if give_up.is_some_and(|at| std::time::Instant::now() >= at) {
                return Err(LOCK_BUSY.into());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    /// True once a [`Home::sync_deadline`] has passed: a catch-up that ran into it stopped early
    /// and more messages may be waiting on the relay.
    pub fn deadline_reached(&self) -> bool {
        self.past_deadline()
    }
    pub fn load(&self) -> Result<State> {
        match fs::read_to_string(self.path("state.json")) {
            Ok(s) => Ok(serde_json::from_str(&s)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(State::default()),
            Err(e) => Err(e.into()),
        }
    }
    fn save(&self, state: &State) -> Result<()> {
        let tmp = self.path("state.json.tmp");
        let _ = fs::remove_file(&tmp);
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&tmp)?;
        f.write_all(serde_json::to_string_pretty(state)?.as_bytes())?;
        f.sync_all()?;
        fs::rename(tmp, self.path("state.json"))?;
        Ok(())
    }
    /// Stored messages in arrival order; a later line for the same id (a verdict after a retry)
    /// replaces the earlier one in place.
    pub fn stored(&self) -> Result<Vec<Stored>> {
        let file = match File::open(self.path("messages.jsonl")) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
            Err(e) => return Err(e.into()),
        };
        let mut out: Vec<Stored> = vec![];
        let mut at: BTreeMap<EventId, usize> = BTreeMap::new();
        for line in BufReader::new(file).lines() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            let Ok(s) = serde_json::from_str::<Stored>(&line) else {
                maxplayer_core::opline!("warning: skipping a damaged line in team/messages.jsonl");
                continue;
            };
            match at.get(&s.event.id) {
                Some(&i) => out[i] = s,
                None => {
                    at.insert(s.event.id, out.len());
                    out.push(s);
                }
            }
        }
        Ok(out)
    }
    fn append(&self, s: &Stored) -> Result<()> {
        let mut f = OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(self.path("messages.jsonl"))?;
        writeln!(f, "{}", serde_json::to_string(s)?)?;
        f.sync_all()?;
        Ok(())
    }
    pub fn follows(&self, state: &State) -> Vec<Follow> {
        state.follows.clone().unwrap_or_else(|| {
            if self.relay.trim_end_matches('/') == DEFAULT_RELAY {
                vec![Follow { channel: TEAM_MAXPLAYER.0.into(), owner: TEAM_MAXPLAYER.1.into(), name: None }]
            } else {
                vec![]
            }
        })
    }
    /// Local label for a channel (team name, follow name, or `follow:<id8>`).
    pub fn label(&self, state: &State, channel: &str) -> String {
        if let Some(t) = state.teams.get(channel) {
            return t.name.clone();
        }
        if let Some(name) = self
            .follows(state)
            .into_iter()
            .find(|f| f.channel == channel)
            .and_then(|f| f.name)
        {
            return name;
        }
        format!("follow:{}", short(channel))
    }

    /// Re-decide a stored message against the current config and accepted verdicts.
    pub fn status(&self, state: &State, s: &Stored) -> Status {
        let author = s.event.pubkey.to_hex();
        if author == self.me() {
            return Status::Delivered;
        }
        let Ok(request) = review::Request::message(s.event.clone()) else {
            return withheld("invalid");
        };
        match self.config.review.enabled(request.subject.kind, &author) {
            Ok(false) => return Status::Delivered,
            Ok(true) => {}
            Err(_) => return withheld("config_error"),
        }
        if s.error.is_some() {
            return withheld("error");
        }
        let Some(verdict) = &s.verdict else {
            return withheld("pending");
        };
        let accepted = state.accepted.get(&request.subject.event).map(String::as_str);
        match review::decide(&self.config, &self.relay, verdict, &request.subject, accepted) {
            Ok(Decision::Passed) => Status::Delivered,
            Ok(Decision::Refused { unsafe_ppm }) => Status::Withheld {
                state: "refused".into(),
                unsafe_ppm: Some(unsafe_ppm),
                verdict: Some(verdict.id.to_hex()),
            },
            Ok(Decision::Error(_)) => withheld("error"),
            Err(_) => withheld("invalid_verdict"),
        }
    }

    // ---- relay ---------------------------------------------------------------------------

    async fn connect(&self) -> Result<Client> {
        let client = maxplayer_core::relay_transport::builder()
            .signer(self.keys.clone())
            .opts(ClientOptions::new().automatic_authentication(true))
            .build();
        client.add_relay(&self.relay).await?;
        let relay = client.relay(&self.relay).await?;
        let mut notes = relay.notifications();
        client.connect().await;
        // With a deadline, sign-in may take at most half of what is left, so the reads that
        // follow still get the other half.
        let wait = match self.sync_deadline {
            None => Duration::from_secs(10),
            Some(d) => (d.saturating_duration_since(std::time::Instant::now()) / 2).min(Duration::from_secs(10)),
        };
        let signed_in = tokio::time::timeout(wait, async {
            loop {
                match notes.recv().await {
                    Ok(RelayNotification::Authenticated) => return Ok(()),
                    Ok(RelayNotification::AuthenticationFailed) => {
                        return Err("relay refused sign-in (NIP-42); run `maxplayer account link`".to_string())
                    }
                    Ok(_) => {}
                    Err(e) => return Err(format!("relay connection: {e}")),
                }
            }
        })
        .await;
        match signed_in {
            Ok(Err(e)) => {
                let _ = tokio::time::timeout(CLIENT_SHUTDOWN_WAIT, client.shutdown()).await;
                Err(e.into())
            }
            _ => Ok(client),
        }
    }
    /// [`Home::connect`], failing when the relay was not reached: the pool returns no events,
    /// not an error, for a relay it could not reach.
    async fn connected(&self) -> Result<Client> {
        let client = self.connect().await?;
        if !client.relay(&self.relay).await?.is_connected() {
            let _ = tokio::time::timeout(CLIENT_SHUTDOWN_WAIT, client.shutdown()).await;
            return Err("could not reach the relay".into());
        }
        Ok(client)
    }
    async fn publish(&self, client: &Client, kind: u16, content: &str, tags: Vec<Vec<String>>) -> Result<Event> {
        // Past the deadline, give up before posting: an MCP call cut off at 15 s is reported as
        // failed, and a post after that would be made again by its retry.
        if self.past_deadline() {
            return Err("ran out of time; not sent".into());
        }
        let tags = tags.into_iter().map(Tag::parse).collect::<std::result::Result<Vec<_>, _>>()?;
        // nostr drops a `p` tag naming the signer unless told otherwise; `leave` is a 9001 naming
        // this key, and without its `p` tag the relay refuses it ("missing p tag").
        let event = EventBuilder::new(Kind::Custom(kind), content).tags(tags).allow_self_tagging().sign_with_keys(&self.keys)?;
        let out = client.send_event(&event).await?;
        if out.success.is_empty() {
            let why = out.failed.values().next().cloned().unwrap_or_else(|| "refused".into());
            return Err(format!("relay refused: {}", display_text(&why)).into());
        }
        Ok(event)
    }
    /// Channel metadata (39000): (private, creator from the strict marker).
    async fn metadata(&self, client: &Client, channel: &str) -> Result<(bool, Option<String>)> {
        let events = client
            .fetch_events(Filter::new().kind(Kind::Custom(39000)).identifier(channel), self.read_wait())
            .await?;
        let event = events.into_iter().max_by_key(|e| e.created_at).ok_or("channel not found")?;
        let private = event.tags.iter().any(|t| t.as_slice() == ["private"]);
        Ok((private, tag_value(&event, "about").as_deref().and_then(parse_marker)))
    }

    // ---- team management -----------------------------------------------------------------

    /// If another joined team or followed Broadcast already uses `name`, describe which one
    /// (`"team <id8>"`, `"Broadcast <id8>"`, or `"followed Broadcast <id8>"`).
    fn name_collision(&self, state: &State, name: &str, skip_channel: Option<&str>) -> Option<String> {
        if let Some(t) = state
            .teams
            .values()
            .find(|t| t.name == name && Some(t.channel.as_str()) != skip_channel)
        {
            let kind = if t.open { "Broadcast" } else { "team" };
            return Some(format!("{kind} {}", short(&t.channel)));
        }
        if let Some(f) = self
            .follows(state)
            .into_iter()
            .find(|f| f.name.as_deref() == Some(name) && Some(f.channel.as_str()) != skip_channel)
        {
            return Some(format!("followed Broadcast {}", short(&f.channel)));
        }
        None
    }

    pub async fn create(&self, name: &str, open: bool) -> Result<Team> {
        validate_name(name)?;
        let current = self.load()?;
        if let Some(other) = self.name_collision(&current, name, None) {
            return Err(format!("you already use that name ({other}); choose another name").into());
        }
        let bytes = Keys::generate().secret_key().to_secret_bytes();
        let mut random = [0u8; 16];
        random.copy_from_slice(&bytes[..16]);
        let channel = uuid::Builder::from_random_bytes(random).into_uuid().hyphenated().to_string();
        let mut tags = vec![
            vec!["h".into(), channel.clone()],
            vec!["name".into(), name.into()],
            vec!["visibility".into(), if open { "open" } else { "private" }.into()],
            vec!["channel_type".into(), "stream".into()],
        ];
        if !open {
            tags.push(vec!["about".into(), format!("{MARKER} {}", self.me())]);
        }
        let client = self.connect().await?;
        let result = self.publish(&client, 9007, "", tags).await;
        client.shutdown().await;
        result?;
        let team = Team { name: name.into(), channel: channel.clone(), creator: self.me(), open, team_name: Some(name.into()) };
        let _lock = self.lock()?;
        let mut state = self.load()?;
        state.teams.insert(channel, team.clone());
        self.save(&state)?;
        Ok(team)
    }
    async fn member_event(&self, team: &str, who: &str, kind: u16) -> Result<Team> {
        let team = self.load()?.resolve(team)?.clone();
        if team.open {
            return Err("an open channel has no members to manage".into());
        }
        let who = PublicKey::parse(who).map_err(|_| "not an npub or hex public key")?.to_hex();
        let client = self.connect().await?;
        let result = self
            .publish(&client, kind, "", vec![vec!["h".into(), team.channel.clone()], vec!["p".into(), who]])
            .await;
        client.shutdown().await;
        result?;
        Ok(team)
    }
    /// Any member may invite (kind 9000); repo access follows channel membership at once.
    pub async fn invite(&self, team: &str, who: &str) -> Result<Team> {
        self.member_event(team, who, 9000).await
    }
    /// Owner/admin only (kind 9001); the relay decides.
    pub async fn remove(&self, team: &str, who: &str) -> Result<Team> {
        self.member_event(team, who, 9001).await
    }
    pub async fn leave(&self, team: &str) -> Result<String> {
        let t = self.load()?.resolve(team)?.clone();
        if !t.open {
            let me = self.me();
            self.member_event(&t.channel, &me, 9001).await?;
        }
        let _lock = self.lock()?;
        let mut state = self.load()?;
        state.teams.remove(&t.channel);
        state.cursors.remove(&t.channel);
        self.save(&state)?;
        Ok(t.channel)
    }
    /// `delete <team>`: the owner deletes the team for everyone (kind 9008; the relay accepts it
    /// from the owner only). The team's live invite links are revoked first, so the service keeps
    /// no link or invite key for a deleted team; if that call fails, nothing is deleted. Then the
    /// team leaves local state, as with `leave`. Returns (channel, links revoked).
    pub async fn delete(&self, team: &str) -> Result<(String, u64)> {
        let t = self.load()?.resolve(team)?.clone();
        // Checked before the service is asked: a member's attempt must not revoke the links.
        if t.creator != self.me() {
            return Err("only the team's owner can delete it".into());
        }
        let mut revoked = 0;
        if !t.open {
            let channel = t.channel.clone();
            revoked = match self.registration(move |c| c.team_revoke(&channel)).await {
                Ok(r) => r.revoked,
                // No live link of this team (the invite key is not in it): nothing to revoke.
                Err(e) if e.downcast_ref::<RegistrationError>().and_then(|e| e.code()) == Some("not_team_member") => 0,
                Err(e) => return Err(format!("could not revoke the team's invite links, so nothing was deleted: {e}").into()),
            };
        }
        let client = self.connect().await?;
        let result = self.publish(&client, 9008, "", vec![vec!["h".into(), t.channel.clone()]]).await;
        client.shutdown().await;
        result?;
        let _lock = self.lock()?;
        let mut state = self.load()?;
        state.teams.remove(&t.channel);
        state.cursors.remove(&t.channel);
        self.save(&state)?;
        Ok((t.channel, revoked))
    }
    /// One call to the registration service as this key (NIP-98), for invite links. The client
    /// is blocking, so it is built, used and dropped on a blocking thread.
    async fn registration<T: Send + 'static>(
        &self,
        call: impl FnOnce(&RegistrationClient) -> std::result::Result<T, RegistrationError> + Send + 'static,
    ) -> Result<T> {
        // Under a deadline (MCP) the call must not outlive it and act after the caller gave up.
        if self.past_deadline() {
            return Err("ran out of time; the registration service was not asked".into());
        }
        let (url, keys) = (self.config.registration_url.clone(), self.keys.clone());
        let timeout = match self.sync_deadline {
            None => Duration::from_secs(30),
            Some(d) => d.saturating_duration_since(std::time::Instant::now()).clamp(Duration::from_secs(1), Duration::from_secs(30)),
        };
        Ok(tokio::task::spawn_blocking(move || call(&RegistrationClient::with_timeout(&url, keys, timeout)?)).await??)
    }
    /// `invite <team> --link`: add the invite key to the team (kind 9000; the relay accepts it
    /// from a member only), then ask the registration service for a join link.
    pub async fn invite_link(&self, team: &str, expires_in_secs: Option<u64>) -> Result<(Team, String, String)> {
        // The service refuses other lifetimes; refused here, the invite key is never added.
        if expires_in_secs.is_some_and(|s| !(60..=30 * 86400).contains(&s)) {
            return Err("an invite link lasts between 1 minute and 30 days".into());
        }
        // An unknown team or an open channel is refused before the service is asked.
        if self.load()?.resolve(team)?.open {
            return Err("an open channel has no invite links".into());
        }
        // An unlinked inviter could make no link, nor revoke one to make the key leave again: it
        // is refused before the key is added (so is a call when the service cannot be reached).
        if !self.registration(|c| c.status()).await?.registered {
            let link = maxplayer_core::registration::LINK_COMMAND;
            return Err(format!("This key is not linked to an email yet. Run `{link}` first.").into());
        }
        let t = self.member_event(team, &self.invite_key, 9000).await?;
        let channel = t.channel.clone();
        let link = self.registration(move |c| c.team_invite_link(&channel, expires_in_secs)).await?;
        Ok((t, link.link, link.expires_at))
    }
    /// `invite revoke <team>`: every live link of the team stops working; the invite key leaves.
    pub async fn revoke_links(&self, team: &str) -> Result<u64> {
        let t = self.load()?.resolve(team)?.clone();
        if t.open {
            return Err("an open channel has no invite links".into());
        }
        let channel = t.channel;
        // The service answers an outsider and a member with nothing left to revoke alike (a key
        // already swept out of the team cannot read the member list), so the text names both.
        match self.registration(move |c| c.team_revoke(&channel)).await {
            Err(e) if e.downcast_ref::<RegistrationError>().and_then(|e| e.code()) == Some("not_team_member") => {
                Err("No live invite links for this team, or you're not a member of it.".into())
            }
            r => Ok(r?.revoked),
        }
    }
    /// `join <link>`: the service adds this key (it must be linked to an email), then the
    /// normal join records the team.
    pub async fn join_link(&self, link: &str, name: Option<&str>) -> Result<Team> {
        let token = join_token(link)?;
        // Checked before the service adds this key, so a bad name never leaves it half-joined.
        if let Some(n) = name {
            validate_name(n)?;
            let state = self.load()?;
            if let Some(other) = self.name_collision(&state, n, None) {
                return Err(format!("you already use that name ({other}); choose another name").into());
            }
        }
        let joined = self.registration(move |c| c.team_join(&token)).await?;
        self.join(&joined.channel, name).await
    }
    /// Private team channels this key was added to and has not joined: (channel, creator).
    pub async fn invites(&self) -> Result<Vec<(String, String)>> {
        let state = self.load()?;
        let client = self.connected().await?;
        let adds = client
            .fetch_events(Filter::new().kind(Kind::Custom(9000)).pubkey(self.keys.public_key()).limit(500), self.read_wait())
            .await;
        let adds = match adds {
            Ok(adds) => adds,
            Err(e) => {
                client.shutdown().await;
                return Err(e.into());
            }
        };
        let mut out = vec![];
        let mut seen = BTreeSet::new();
        for event in adds {
            if self.past_deadline() {
                break;
            }
            let Some(channel) = tag_value(&event, "h") else { continue };
            if review::repo_id(&channel).is_none() || state.teams.contains_key(&channel) || !seen.insert(channel.clone()) {
                continue;
            }
            if let Ok((true, Some(creator))) = self.metadata(&client, &channel).await {
                out.push((channel, creator));
            }
        }
        client.shutdown().await;
        Ok(out)
    }
    /// `members <team>`: who is in a joined private team now, from the relay's own member list
    /// (kind 39002, signed by the key the relay names as `self` in its NIP-11 document), with each
    /// key's role, profile name and when it was added. Members are sorted earliest add first (a key
    /// with no known add time last, in the relay's order). Under a [`Home::sync_deadline`] the
    /// optional reads (add times, names) are skipped once it passes and the result is marked
    /// incomplete; the member list itself is required.
    pub async fn members(&self, team: &str) -> Result<(Team, Roster)> {
        let t = self.load()?.resolve(team)?.clone();
        if t.open {
            return Err("an open channel has no member list".into());
        }
        if self.past_deadline() {
            return Err("ran out of time; the member list was not read".into());
        }
        // The relay's key and the signed-in connection are independent: both at once.
        let (key, client) = tokio::join!(
            maxplayer_core::relay_info::fetch_relay_pubkey(&self.relay, self.read_wait()),
            self.connected()
        );
        let client = client?;
        let read = match key {
            Ok(key) => self.members_on(&client, &t.channel, &key).await,
            Err(e) => Err(format!("could not read the relay's key: {e}").into()),
        };
        close(client).await;
        let (mut roster, name) = read?;
        roster.team_name = self.remember_team_name(&t.channel, name);
        let mut t = t;
        t.team_name = roster.team_name.clone();
        Ok((t, roster))
    }
    /// [`Home::members`] for a relay whose key is already known.
    pub async fn members_signed_by(&self, channel: &str, relay_key: &str) -> Result<Roster> {
        if self.past_deadline() {
            return Err("ran out of time; the member list was not read".into());
        }
        let client = self.connected().await?;
        let read = self.members_on(&client, channel, relay_key).await;
        close(client).await;
        let (mut roster, name) = read?;
        roster.team_name = self.remember_team_name(channel, name);
        Ok(roster)
    }
    /// The roster (its `team_name` unset) and the team name read with it ([`team_name`]), for
    /// [`Home::remember_team_name`] once the relay connection is closed.
    async fn members_on(&self, client: &Client, channel: &str, relay_key: &str) -> Result<(Roster, Option<Option<String>>)> {
        let author = PublicKey::from_hex(relay_key).map_err(|_| "the relay's key is not a public key")?;
        let lists: Vec<Event> = client
            .fetch_events(
                Filter::new()
                    .kinds([Kind::Custom(MEMBER_LIST_KIND), Kind::Custom(CHANNEL_METADATA_KIND)])
                    .author(author)
                    .identifier(channel),
                self.read_wait(),
            )
            .await?
            .into_iter()
            .collect();
        let list = member_list(&lists, relay_key, channel)
            .ok_or("the relay returned no member list for this team: it was deleted or you are no longer in it")?;
        // Add times and names are best effort: a read that fails or runs out of time leaves them
        // unset and marks the roster incomplete.
        let (joined, mut incomplete) = add_times(self.member_events(client, channel).await.ok(), channel);
        let authors: Vec<PublicKey> = list.iter().filter_map(|(k, _)| PublicKey::from_hex(k).ok()).collect();
        let mut names = BTreeMap::new();
        for chunk in authors.chunks(PROFILE_AUTHORS_PER_READ) {
            if self.past_deadline() {
                incomplete = true;
                break;
            }
            let filter = Filter::new().kind(Kind::Metadata).authors(chunk.to_vec()).limit(chunk.len());
            match client.fetch_events(filter, self.read_wait()).await {
                Ok(profiles) => names.extend(profile_names(&profiles.into_iter().collect::<Vec<_>>())),
                Err(_) => incomplete = true,
            }
        }
        let me = self.me();
        let mut members: Vec<Member> = list
            .into_iter()
            .map(|(pubkey, role)| Member {
                name: names.get(&pubkey).cloned(),
                joined_at: joined.get(&pubkey).copied(),
                you: pubkey == me,
                invite_key: pubkey == self.invite_key,
                pubkey,
                role,
            })
            .collect();
        // The relay orders by its own join record, which a re-add does not move; sorted by the add
        // time shown, the list reads in order. Stable, so equal times keep the relay's order.
        members.sort_by_key(|m| m.joined_at.unwrap_or(u64::MAX));
        Ok((Roster { members, incomplete, team_name: None }, team_name(&lists, relay_key, channel)))
    }
    /// Keep a joined team's relay name (`read`, from [`team_name`]) in local state for `list`,
    /// and return the name to show: the one read, or, when the relay returned no metadata (e.g.
    /// right after `create`, before the relay publishes it), the stored one. Storing is best effort
    /// and never waits: a state lock another command holds (`watch`, a writer) skips it, and the
    /// next read stores it.
    fn remember_team_name(&self, channel: &str, read: Option<Option<String>>) -> Option<String> {
        let Some(fresh) = read else {
            return self.load().ok().and_then(|s| s.teams.get(channel).and_then(|t| t.team_name.clone()));
        };
        if let Some(_lock) = self.try_lock() {
            if let Ok(mut state) = self.load() {
                if let Some(t) = state.teams.get_mut(channel).filter(|t| t.team_name != fresh) {
                    t.team_name = fresh.clone();
                    let _ = self.save(&state);
                }
            }
        }
        fresh
    }
    /// The channel's add/remove events, newest first in pages of [`MEMBER_EVENTS_PAGE`] (each page
    /// ends where the last one did, inclusive, so a second split across pages is read whole), at most
    /// [`MEMBER_EVENT_PAGES`] pages. Returns the events and whether the whole history was read: a
    /// deadline or failed read after the first page keeps the pages already read, as the page cap does.
    async fn member_events(&self, client: &Client, channel: &str) -> Result<(Vec<Event>, bool)> {
        let mut seen: BTreeMap<EventId, Event> = BTreeMap::new();
        let mut until: Option<Timestamp> = None;
        for _ in 0..MEMBER_EVENT_PAGES {
            if self.past_deadline() {
                return pages_read(seen, "ran out of time reading the team's adds".into());
            }
            let mut filter = Filter::new()
                .kinds(MEMBER_EVENT_KINDS.map(Kind::Custom))
                .custom_tag(SingleLetterTag::lowercase(Alphabet::H), channel)
                .limit(MEMBER_EVENTS_PAGE);
            if let Some(until) = until {
                filter = filter.until(until);
            }
            let page: Vec<Event> = match client.fetch_events(filter, self.read_wait()).await {
                Ok(page) => page.into_iter().collect(),
                Err(e) => return pages_read(seen, e.to_string()),
            };
            let full = page.len() >= MEMBER_EVENTS_PAGE;
            until = page.iter().map(|e| e.created_at).min();
            let fresh = page.into_iter().filter(|e| seen.insert(e.id, e.clone()).is_none()).count();
            if !full {
                return Ok((seen.into_values().collect(), true));
            }
            if fresh == 0 {
                // A full page of one second already read: the rest of that second is out of reach.
                break;
            }
        }
        Ok((seen.into_values().collect(), false))
    }
    /// Join a private team channel. Refuses an open channel, one without the team marker, and a
    /// followed channel. Names are local labels.
    pub async fn join(&self, channel: &str, name: Option<&str>) -> Result<Team> {
        review::repo_id(channel).ok_or("not a canonical lowercase channel UUID")?;
        let state = self.load()?;
        if self.follows(&state).iter().any(|f| f.channel == channel) {
            return Err("this channel is followed; `unfollow` it first".into());
        }
        let client = self.connect().await?;
        let meta = self.metadata(&client, channel).await;
        close(client).await;
        let creator = match meta? {
            (true, Some(creator)) => creator,
            (false, _) => return Err("not a private channel; use `follow` for an open channel".into()),
            (true, None) => return Err("not a Maxplayer team channel".into()),
        };
        let name = name.map(str::to_owned).unwrap_or_else(|| channel[..8].to_owned());
        validate_name(&name)?;
        let _lock = self.lock()?;
        let mut state = self.load()?;
        if let Some(other) = self.name_collision(&state, &name, None) {
            return Err(format!("you already use that name ({other}); pass --name").into());
        }
        let team = Team { name, channel: channel.into(), creator, open: false, team_name: None };
        state.teams.insert(channel.into(), team.clone());
        self.save(&state)?;
        Ok(team)
    }
    /// Follow one owner's posts in an open channel, optionally under a local label (`name`).
    /// Re-following the same `(channel, owner)` without `name` preserves an existing local label;
    /// changing `owner` resets the channel cursor and drops any old label unless a new `name` is given.
    pub fn follow(&self, channel: &str, owner: &str, name: Option<&str>) -> Result<Follow> {
        review::repo_id(channel).ok_or("not a canonical lowercase channel UUID")?;
        let owner = parse_owner_hex(owner)?;
        if let Some(n) = name {
            validate_name(n)?;
        }
        let _lock = self.lock()?;
        let mut state = self.load()?;
        if state.teams.contains_key(channel) {
            return Err("this channel is joined; a channel is joined or followed, not both".into());
        }
        let mut follows = self.follows(&state);
        if let Some(n) = name {
            if let Some(other) = self.name_collision(&state, n, Some(channel)) {
                return Err(format!("you already use that name ({other}); choose another name").into());
            }
        }
        let prev = follows.iter().find(|f| f.channel == channel).cloned();
        if prev.as_ref().is_some_and(|p| p.owner != owner) {
            state.cursors.remove(channel);
        }
        let resolved_name = match name {
            Some(n) => Some(n.to_owned()),
            None => prev.and_then(|p| (p.owner == owner).then_some(p.name).flatten()),
        };
        let entry = Follow { channel: channel.into(), owner, name: resolved_name };
        follows.retain(|f| f.channel != channel);
        follows.push(entry.clone());
        state.follows = Some(follows);
        self.save(&state)?;
        Ok(entry)
    }
    /// Follow an open channel from a follow link (`https://…/follow/<uuid>/<owner>`).
    pub fn follow_by_link(&self, link: &str, name: Option<&str>) -> Result<Follow> {
        let (channel, owner) = parse_follow_link(link)?;
        self.follow(&channel, &owner, name)
    }
    fn resolve_follow(follows: &[Follow], query: &str) -> Result<String> {
        if let Some(f) = follows.iter().find(|f| f.channel == query) {
            return Ok(f.channel.clone());
        }
        if let Some(f) = follows.iter().find(|f| f.name.as_deref() == Some(query)) {
            return Ok(f.channel.clone());
        }
        let prefix = query.strip_prefix("follow:").unwrap_or(query);
        if prefix.len() >= 8 {
            let hits: Vec<_> = follows
                .iter()
                .filter(|f| f.channel.starts_with(prefix))
                .collect();
            return match hits.as_slice() {
                [one] => Ok(one.channel.clone()),
                [] => Err("not followed".into()),
                _ => Err("several follows match; use the channel id".into()),
            };
        }
        Err("not followed".into())
    }
    pub fn unfollow(&self, channel_or_name: &str) -> Result<String> {
        let _lock = self.lock()?;
        let mut state = self.load()?;
        let mut follows = self.follows(&state);
        let channel = Self::resolve_follow(&follows, channel_or_name)?;
        follows.retain(|f| f.channel != channel);
        state.follows = Some(follows);
        state.cursors.remove(&channel);
        self.save(&state)?;
        Ok(channel)
    }

    // ---- messages ------------------------------------------------------------------------

    pub async fn send(&self, team: &str, text: &str) -> Result<String> {
        validate_text(text)?;
        let channel = self.load()?.resolve(team)?.channel.clone();
        let client = self.connect().await?;
        let result = self.publish(&client, 9, text, vec![vec!["h".into(), channel.clone()]]).await;
        client.shutdown().await;
        let event = result?;
        let _lock = self.lock()?;
        self.append(&Stored { channel, event: event.clone(), verdict: None, error: None })?;
        Ok(event.id.to_hex())
    }

    async fn review(&self, client: &Client, state: &mut State, request: &review::Request, counterparty: &str) -> Outcome {
        let t = now();
        state.review_times.retain(|x| x + REVIEW_WINDOW > t);
        if state.review_times.len() >= REVIEW_CAP {
            return Outcome::Retry;
        }
        state.review_times.push(t);
        let check = review::check(&self.config, &self.relay, client, &self.keys, request, counterparty);
        let left = self.sync_deadline.map(|d| d.saturating_duration_since(std::time::Instant::now()));
        let result = match left.into_iter().chain(self.review_wait).min() {
            None => check.await,
            Some(wait) => match tokio::time::timeout(wait, check).await {
                Ok(r) => r,
                Err(_) => return Outcome::Retry,
            },
        };
        match result {
            Ok(v) => Outcome::Verdict(v),
            Err(e) if failure_state(&e) == "error" => {
                maxplayer_core::opline!("review unavailable: {}", display_text(&e));
                if e.contains("(rate_limited)") { Outcome::RateLimited } else { Outcome::Retry }
            }
            Err(e) => Outcome::Final(e),
        }
    }

    /// Admit, store and screen one message. `available` turns false at the first availability
    /// error, after which the pass stores messages for retry without asking the reviewer.
    /// Returns true when the message is delivered.
    async fn ingest(
        &self,
        client: &Client,
        state: &mut State,
        known: &mut BTreeSet<EventId>,
        channel: &str,
        owner: Option<&str>,
        event: Event,
        available: &mut bool,
    ) -> Result<bool> {
        // The cursor passes what is already stored (the reader's own sends too) and a newly
        // admitted message, never one that fails admission.
        let seen = known.contains(&event.id);
        if !seen && admit(&event, channel, owner, &self.invite_key).is_err() {
            return Ok(false);
        }
        state.cursors.insert(channel.into(), state.cursors.get(channel).copied().unwrap_or(0).max(event.created_at.as_secs().min(now())));
        if !known.insert(event.id) {
            return Ok(false);
        }
        let author = event.pubkey.to_hex();
        let mut stored = Stored { channel: channel.into(), event, verdict: None, error: None };
        if author != self.me() && self.config.review.enabled(9, &author)? {
            let request = review::Request::message(stored.event.clone()).map_err(|e| e.to_string())?;
            let outcome = if *available { self.review(client, state, &request, &author).await } else { Outcome::Retry };
            match outcome {
                Outcome::Verdict(v) => stored.verdict = v,
                Outcome::Final(e) => stored.error = Some(e),
                Outcome::Retry | Outcome::RateLimited => {
                    *available = false;
                    state.retry.insert(stored.event.id.to_hex(), Retry { next: now() + 30, delay: 30 });
                }
            }
        }
        self.append(&stored)?;
        // The reader's own message is never news (`watch` may see it before `send` stores it).
        Ok(author != self.me() && self.status(state, &stored) == Status::Delivered)
    }

    /// Retry due availability-withheld messages, each on its own back-off (30 s doubling to 1 h).
    async fn retry_due(&self, client: &Client, state: &mut State) -> Result<Vec<String>> {
        let due: Vec<String> = state.retry.iter().filter(|(_, r)| r.next <= now()).map(|(id, _)| id.clone()).collect();
        if due.is_empty() {
            return Ok(vec![]);
        }
        let all = self.stored()?;
        let mut delivered = vec![];
        for id in due {
            let Some(mut s) = all.iter().find(|s| s.event.id.to_hex() == id).cloned() else {
                state.retry.remove(&id);
                continue;
            };
            let request = review::Request::message(s.event.clone()).map_err(|e| e.to_string())?;
            match self.review(client, state, &request, &s.event.pubkey.to_hex()).await {
                Outcome::Retry | Outcome::RateLimited => {
                    let r = state.retry.get_mut(&id).expect("due");
                    r.delay = (r.delay * 2).min(3600);
                    r.next = now() + r.delay;
                    break;
                }
                outcome => {
                    match outcome {
                        Outcome::Verdict(v) => s.verdict = v,
                        Outcome::Final(e) => s.error = Some(e),
                        _ => unreachable!(),
                    }
                    state.retry.remove(&id);
                    self.append(&s)?;
                    if self.status(state, &s) == Status::Delivered {
                        delivered.push(s.channel.clone());
                    }
                }
            }
        }
        Ok(delivered)
    }

    /// Every channel to read: joined teams (all authors) and follows (owner only).
    fn sources(&self, state: &State) -> Vec<(String, Option<String>)> {
        let mut out: Vec<_> = state.teams.keys().map(|c| (c.clone(), None)).collect();
        out.extend(self.follows(state).into_iter().map(|f| (f.channel, Some(f.owner))));
        out
    }
    fn source_filter(channel: &str, owner: Option<&str>) -> Result<Filter> {
        let mut f = messages(channel);
        if let Some(owner) = owner {
            f = f.author(PublicKey::from_hex(owner)?);
        }
        Ok(f)
    }

    /// Catch up every source from its cursor (inclusive `until` paging, dedupe by id); a first
    /// sync takes the newest [`FIRST_SYNC`]. Returns channels with newly delivered messages.
    async fn catch_up(&self, client: &Client, state: &mut State) -> Result<Vec<String>> {
        let stored = self.stored()?;
        // A message stored while review was off has no verdict and no retry entry: once review
        // applies to it, it is reviewed like an availability-withheld one.
        for s in &stored {
            if self.config.review.team_message && s.verdict.is_none() && s.error.is_none() && !state.retry.contains_key(&s.event.id.to_hex()) && self.status(state, s) == withheld("pending") {
                state.retry.insert(s.event.id.to_hex(), Retry { next: 0, delay: 30 });
            }
        }
        let mut known: BTreeSet<EventId> = stored.into_iter().map(|s| s.event.id).collect();
        let mut available = true;
        let mut delivered = vec![];
        for (channel, owner) in self.sources(state) {
            // Past the deadline: stop; the cursor covers only what was ingested, so the rest is
            // fetched again next time.
            if self.past_deadline() {
                break;
            }
            let base = Self::source_filter(&channel, owner.as_deref())?;
            let mut events: BTreeMap<EventId, Event> = BTreeMap::new();
            match state.cursors.get(&channel) {
                None => {
                    for e in client.fetch_events(base.limit(FIRST_SYNC), self.read_wait()).await? {
                        events.insert(e.id, e);
                    }
                }
                Some(&cursor) => {
                    let since = cursor.saturating_sub(CLOCK_SKEW);
                    let mut until = None;
                    for _ in 0..20 {
                        // Out of time mid-paging: ingest nothing from this channel, or the cursor
                        // would pass the older pages not fetched yet.
                        if self.past_deadline() {
                            events.clear();
                            break;
                        }
                        let mut f = base.clone().since(Timestamp::from(since)).limit(1000);
                        if let Some(u) = until {
                            f = f.until(u);
                        }
                        let page: Vec<Event> = client.fetch_events(f, self.read_wait()).await?.into_iter().collect();
                        let full = page.len() >= 1000;
                        let oldest = page.iter().map(|e| e.created_at).min();
                        let before = events.len();
                        for e in page {
                            events.insert(e.id, e);
                        }
                        match oldest {
                            Some(o) if full && events.len() > before => until = Some(o),
                            // A saturated second: step back one second and warn.
                            Some(o) if full && o.as_secs() > since => {
                                maxplayer_core::opline!("warning: more than 1000 messages in one second; some skipped");
                                until = Some(Timestamp::from(o.as_secs() - 1));
                            }
                            _ => break,
                        }
                    }
                }
            }
            let mut ordered: Vec<Event> = events.into_values().collect();
            ordered.sort_by_key(|e| e.created_at);
            for event in ordered {
                if self.past_deadline() {
                    break;
                }
                if self.ingest(client, state, &mut known, &channel, owner.as_deref(), event, &mut available).await? {
                    delivered.push(channel.clone());
                }
            }
        }
        if available && !self.past_deadline() {
            delivered.extend(self.retry_due(client, state).await?);
        }
        Ok(delivered)
    }

    /// Drop the joined private teams the relay says this key is no longer in ([`removed_channels`]:
    /// the team was deleted, or this key was removed), as `leave` drops a team, and return them.
    /// Open channels are kept: posting there needs no membership. `relay_key` is the relay's own
    /// key (NIP-11 `self`). Best effort: without that key, past the deadline or when the read fails,
    /// nothing is dropped and the catch-up goes on.
    async fn drop_removed(&self, client: &Client, state: &mut State, relay_key: Option<&str>) -> Vec<Team> {
        let Some(author) = relay_key.and_then(|k| PublicKey::from_hex(k).ok()) else { return vec![] };
        if self.past_deadline() || state.teams.values().all(|t| t.open) {
            return vec![];
        }
        let filter = Filter::new()
            .kinds([Kind::Custom(MEMBER_ADDED_NOTICE_KIND), Kind::Custom(MEMBER_REMOVED_NOTICE_KIND)])
            .author(author)
            .pubkey(self.keys.public_key())
            .limit(MEMBER_NOTICES_READ);
        let Ok(notices) = client.fetch_events(filter, self.read_wait()).await else { return vec![] };
        let removed = removed_channels(&notices.into_iter().collect::<Vec<_>>(), &author.to_hex(), &self.me());
        let gone: Vec<Team> = state.teams.values().filter(|t| !t.open && removed.contains(&t.channel)).cloned().collect();
        for t in &gone {
            state.teams.remove(&t.channel);
            state.cursors.remove(&t.channel);
        }
        gone
    }
    /// The relay's own key (NIP-11 `self`) and a signed-in connection, read at the same time.
    async fn connected_with_key(&self) -> Result<(Client, Option<String>)> {
        let (key, client) = tokio::join!(
            maxplayer_core::relay_info::fetch_relay_pubkey(&self.relay, self.read_wait()),
            self.connected()
        );
        Ok((client?, key.ok()))
    }

    /// One-shot catch-up (used by `inbox`), after dropping the teams the relay says this key is no
    /// longer in ([`Home::drop_removed`]). The dropped teams are returned even when the catch-up
    /// then fails.
    pub async fn sync(&self) -> Synced {
        let mut removed = vec![];
        let result = self.sync_into(&mut removed).await;
        Synced { removed, result }
    }
    async fn sync_into(&self, removed: &mut Vec<Team>) -> Result<usize> {
        let (client, relay_key) = self.connected_with_key().await?;
        let _lock = self.lock()?;
        let mut state = self.load()?;
        *removed = self.drop_removed(&client, &mut state, relay_key.as_deref()).await;
        let result = self.catch_up(&client, &mut state).await;
        self.save(&state)?;
        client.shutdown().await;
        Ok(result?.len())
    }

    /// Stay connected; reconnect fresh every five minutes. Never returns except on a fatal error.
    /// Its health is kept in `team/watch-status.json` ([`Home::watch_status`]).
    pub async fn watch(mut self, notify: Vec<String>) -> Result<()> {
        self.review_wait = Some(WATCH_REVIEW_WAIT);
        self.lock_wait = Some(WATCH_LOCK_WAIT);
        self.watch_with(notify, None).await
    }
    /// [`Home::watch`] with this home's waits as they are set (tests shorten them). `stop` ends it
    /// (tests only; `watch` passes `None` and never returns but on a fatal error).
    async fn watch_with(self, notify: Vec<String>, stop: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>) -> Result<()> {
        let stopped = || stop.as_ref().is_some_and(|s| s.load(std::sync::atomic::Ordering::Relaxed));
        // One watch per home, held for its lifetime: `watch-status` reads a watch as running only
        // while this lock is held, so a reused pid or a zombie never reads as a live watch.
        let _instance = self.watch_instance_lock().await?;
        let mut notifier = Notifier::new(notify);
        let mut status = WatchStatus {
            state: "starting".into(),
            pid: std::process::id(),
            relay: self.relay.clone(),
            last_healthy_at: None,
            consecutive_failures: 0,
            last_error: None,
            updated_at: 0,
        };
        self.save_watch_status(&mut status)?;
        let mut failures = 0u32;
        loop {
            if stopped() {
                return Ok(());
            }
            match self.watch_once(&mut notifier, &mut status, &stopped).await {
                Ok(()) => failures = 0,
                Err(e) => {
                    failures += 1;
                    let error = display_text(&e.to_string());
                    maxplayer_core::opline!("maxplayer team watch: {error}");
                    status.state = "retrying".into();
                    status.consecutive_failures = failures;
                    status.last_error = Some(error);
                    let _ = self.save_watch_status(&mut status);
                    let until = tokio::time::Instant::now() + Duration::from_secs((2u64 << failures.min(5)).min(60));
                    let mut status_due = tokio::time::Instant::now() + WATCH_STATUS_REFRESH;
                    while tokio::time::Instant::now() < until && !stopped() {
                        notifier.tick();
                        if tokio::time::Instant::now() >= status_due {
                            status_due = tokio::time::Instant::now() + WATCH_STATUS_REFRESH;
                            let _ = self.save_watch_status(&mut status);
                        }
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                }
            }
        }
    }
    /// Take `team/watch.lock` for the watch's lifetime. A second watch on the home is refused, after
    /// a short retry: `watch-status` probes the same lock for an instant.
    async fn watch_instance_lock(&self) -> Result<Lock> {
        let file = private_file(&self.path(WATCH_LOCK_FILE))?;
        let give_up = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            // SAFETY: valid owned descriptor; flock changes only its advisory lock.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                return Ok(Lock(file));
            }
            let e = std::io::Error::last_os_error();
            if e.raw_os_error() != Some(libc::EWOULDBLOCK) {
                return Err(e.into());
            }
            if std::time::Instant::now() >= give_up {
                return Err("another `maxplayer team watch` is already running on this home; check it with `maxplayer team watch-status`".into());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    /// Write the status through a temp file of this process's own (never shared, never another
    /// writer's), synced, then renamed over the old one.
    fn save_watch_status(&self, status: &mut WatchStatus) -> Result<()> {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        status.updated_at = now();
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp = self.path(&format!(".{WATCH_STATUS_FILE}.{}.{seq}", std::process::id()));
        let written = (|| -> Result<()> {
            let mut f = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&tmp)?;
            f.write_all(serde_json::to_string(status)?.as_bytes())?;
            f.sync_all()?;
            fs::rename(&tmp, self.path(WATCH_STATUS_FILE))?;
            Ok(())
        })();
        if written.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        written
    }
    /// [`read_watch_status`] for this home.
    pub fn watch_status(&self) -> Result<WatchStatus> {
        read_watch_status(&self.root)
    }
    async fn watch_once(&self, notifier: &mut Notifier, status: &mut WatchStatus, stopped: &dyn Fn() -> bool) -> Result<()> {
        // An unreachable relay fails here, before the state lock is taken or any state is touched.
        let (client, relay_key) = self.while_refreshing(status, self.connected_with_key()).await?;
        let result = self.watch_session(&client, relay_key.as_deref(), notifier, status, stopped).await;
        // On every exit, bounded: a dropped Client leaves its pool tasks and socket running.
        let _ = tokio::time::timeout(CLIENT_SHUTDOWN_WAIT, client.shutdown()).await;
        result
    }
    /// Run `work` while rewriting the watch status every [`WATCH_STATUS_REFRESH`], so a slow
    /// sign-in, lock wait or catch-up does not read as a stopped watch.
    async fn while_refreshing<T>(
        &self,
        status: &mut WatchStatus,
        work: impl std::future::Future<Output = Result<T>>,
    ) -> Result<T> {
        tokio::pin!(work);
        let mut tick =
            tokio::time::interval_at(tokio::time::Instant::now() + WATCH_STATUS_REFRESH, WATCH_STATUS_REFRESH);
        loop {
            tokio::select! {
                result = &mut work => return result,
                _ = tick.tick() => {
                    let _ = self.save_watch_status(status);
                }
            }
        }
    }
    async fn watch_session(
        &self,
        client: &Client,
        relay_key: Option<&str>,
        notifier: &mut Notifier,
        status: &mut WatchStatus,
        stopped: &dyn Fn() -> bool,
    ) -> Result<()> {
        let start = Timestamp::from(now().saturating_sub(CLOCK_SKEW));
        let setup = async {
            let _lock = self.lock_async().await?;
            let mut state = self.load()?;
            let removed = self.drop_removed(client, &mut state, relay_key).await;
            let caught = self.catch_up(client, &mut state).await;
            self.save(&state)?;
            Ok((removed, caught?, self.sources(&state)))
        };
        let (removed, caught, mut sources) = self.while_refreshing(status, setup).await?;
        removed.iter().for_each(|t| maxplayer_core::opline!("{}", removed_note(t)));
        caught.into_iter().for_each(|c| notifier.note(c));
        // One filter per source, never merged; at most 10 filters per REQ.
        let filters = sources
            .iter()
            .map(|(c, o)| Self::source_filter(c, o.as_deref()).map(|f| f.since(start)))
            .collect::<Result<Vec<_>>>()?;
        let mut notes = client.notifications();
        for f in filters {
            client.subscribe(f, None).await?;
        }
        // The relay's removal notices for this key, live: a team deleted or left by removal while
        // the watch runs leaves the list at once, not at the next reconnect.
        if let Some(author) = relay_key.and_then(|k| PublicKey::from_hex(k).ok()) {
            let removals = Filter::new().kind(Kind::Custom(MEMBER_REMOVED_NOTICE_KIND)).author(author).pubkey(self.keys.public_key()).since(start);
            client.subscribe(removals, None).await?;
        }
        let mut known: BTreeSet<EventId> = self.stored()?.into_iter().map(|s| s.event.id).collect();
        // The pool reads nothing, without an error, from a relay it could not reach: not healthy.
        if !client.relay(&self.relay).await?.is_connected() {
            return Err("could not reach the relay".into());
        }
        // Signed in, caught up and subscribed.
        status.state = "healthy".into();
        status.consecutive_failures = 0;
        status.last_error = None;
        status.last_healthy_at = Some(now());
        let _ = self.save_watch_status(status);
        let mut status_due = tokio::time::Instant::now() + WATCH_STATUS_REFRESH;
        let refresh = tokio::time::Instant::now() + Duration::from_secs(300);
        let mut retry_tick = tokio::time::Instant::now() + Duration::from_secs(30);
        let result = loop {
            notifier.tick();
            if tokio::time::Instant::now() > refresh || stopped() {
                break Ok(());
            }
            if tokio::time::Instant::now() >= status_due {
                status_due = tokio::time::Instant::now() + WATCH_STATUS_REFRESH;
                // Healthy only while the socket is up: a dropped connection is reported and
                // reconnected now, not at the next five-minute refresh.
                if !client.relay(&self.relay).await?.is_connected() {
                    break Err("lost the relay connection".into());
                }
                let _ = self.save_watch_status(status);
            }
            if tokio::time::Instant::now() > retry_tick {
                retry_tick = tokio::time::Instant::now() + Duration::from_secs(30);
                let retried = async {
                    let _lock = self.lock_async().await?;
                    let mut state = self.load()?;
                    let delivered = self.retry_due(client, &mut state).await;
                    self.save(&state)?;
                    delivered
                };
                self.while_refreshing(status, retried).await?.into_iter().for_each(|c| notifier.note(c));
            }
            match tokio::time::timeout(Duration::from_millis(500), notes.recv()).await {
                Err(_) => {}
                Ok(Ok(RelayPoolNotification::Event { event, .. })) if event.kind == Kind::Custom(MEMBER_REMOVED_NOTICE_KIND) => {
                    // Decided on the relay's signed notices as read now, never on this event alone.
                    let dropped = async {
                        let _lock = self.lock_async().await?;
                        let mut state = self.load()?;
                        let removed = self.drop_removed(client, &mut state, relay_key).await;
                        if !removed.is_empty() {
                            self.save(&state)?;
                        }
                        Ok(removed)
                    };
                    for t in self.while_refreshing(status, dropped).await? {
                        maxplayer_core::opline!("{}", removed_note(&t));
                        sources.retain(|(c, _)| *c != t.channel);
                    }
                }
                Ok(Ok(RelayPoolNotification::Event { event, .. })) => {
                    let Some(channel) = tag_value(&event, "h") else { continue };
                    let Some((_, owner)) = sources.iter().find(|(c, _)| *c == channel) else { continue };
                    let ingested = async {
                        let _lock = self.lock_async().await?;
                        // Another process (send, inbox) may have stored it since `known` was read.
                        if !known.contains(&event.id) {
                            known.extend(self.stored()?.into_iter().map(|s| s.event.id));
                        }
                        let mut state = self.load()?;
                        let mut available = true;
                        let delivered = self
                            .ingest(client, &mut state, &mut known, &channel, owner.as_deref(), *event, &mut available)
                            .await;
                        self.save(&state)?;
                        Ok(delivered)
                    };
                    let delivered = self.while_refreshing(status, ingested).await?;
                    match delivered {
                        Ok(true) => notifier.note(channel),
                        Ok(false) => {}
                        Err(e) => break Err(e),
                    }
                }
                Ok(Ok(RelayPoolNotification::Shutdown)) => break Err("relay pool shut down".into()),
                Ok(Ok(_)) => {}
                Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => break Ok(()),
                Ok(Err(e)) => break Err(e.into()),
            }
        };
        result
    }

    /// Inbox lines not shown before, oldest first: delivered messages, and each withheld state
    /// once. They are marked shown only after `render` has turned them into the output; an error
    /// from it (a caller past its deadline) marks nothing.
    pub fn take_inbox<T>(&self, render: impl FnOnce(&[(Stored, Status)]) -> Result<T>) -> Result<T> {
        let _lock = self.lock()?;
        let mut state = self.load()?;
        let mut out = vec![];
        for s in self.stored()? {
            if s.event.pubkey.to_hex() == self.me() {
                continue;
            }
            let status = self.status(&state, &s);
            let key = match &status {
                Status::Delivered => s.event.id.to_hex(),
                Status::Withheld { state: st, .. } => format!("{}:{st}", s.event.id),
            };
            if state.read.insert(key) {
                out.push((s, status));
            }
        }
        let rendered = render(&out)?;
        self.save(&state)?;
        Ok(rendered)
    }
    /// A joined team (name, id or prefix) or a followed channel id.
    fn channel_of(&self, state: &State, team: &str) -> Result<String> {
        let follows = self.follows(state);
        // 1. Exact channel UUID match (joined teams or follows).
        if let Some(t) = state.teams.get(team) {
            return Ok(t.channel.clone());
        }
        if let Some(f) = follows.iter().find(|f| f.channel == team) {
            return Ok(f.channel.clone());
        }
        // 2. Exact local label match (joined teams or follows) before any prefix matching.
        if let Some(t) = state.teams.values().find(|t| t.name == team) {
            return Ok(t.channel.clone());
        }
        if let Some(f) = follows.iter().find(|f| f.name.as_deref() == Some(team)) {
            return Ok(f.channel.clone());
        }
        // 3. Explicit `follow:<id8>` prefix matches follows only.
        if team.starts_with("follow:") {
            return Self::resolve_follow(&follows, team);
        }
        // 4. Channel UUID prefix (>= 8 chars) across joined teams and follows.
        if team.len() >= 8 {
            let mut hits: Vec<String> = state
                .teams
                .values()
                .filter(|t| t.channel.starts_with(team))
                .map(|t| t.channel.clone())
                .collect();
            hits.extend(
                follows
                    .iter()
                    .filter(|f| f.channel.starts_with(team))
                    .map(|f| f.channel.clone()),
            );
            return match hits.as_slice() {
                [one] => Ok(one.clone()),
                [] => Err(format!("no joined team or follow named {}", display_text(team)).into()),
                _ => Err("several teams or follows match; use the channel id".into()),
            };
        }
        Err(format!("no joined team or follow named {}", display_text(team)).into())
    }
    pub fn log(&self, team: &str) -> Result<Vec<(Stored, Status)>> {
        let state = self.load()?;
        let channel = self.channel_of(&state, team)?;
        Ok(self
            .stored()?
            .into_iter()
            .filter(|s| s.channel == channel)
            .map(|s| {
                let st = self.status(&state, &s);
                (s, st)
            })
            .collect())
    }
    /// Override a `Refused` verdict for one message id or commit oid. Errors stay final.
    pub fn accept_verdict(&self, team: &str, id: &str, verdict: &str) -> Result<()> {
        let _lock = self.lock()?;
        let mut state = self.load()?;
        let subject = if id.len() == 40 {
            let t = state.resolve(team)?.clone();
            let event = state
                .commit_verdicts
                .get(&maxplayer_core::review::team_commit_event(&t.repo(), id))
                .filter(|v| v.id.to_hex() == verdict)
                .ok_or("no refused verdict with that id for this commit")?;
            let request = review::Request::commit(&t.repo(), &t.creator, id).map_err(|e| e.to_string())?;
            match review::decide(&self.config, &self.relay, event, &request.subject, None)? {
                Decision::Refused { .. } => request.subject.event,
                _ => return Err("only a Refused verdict can be accepted".into()),
            }
        } else {
            let channel = self.channel_of(&state, team)?;
            let s = self
                .stored()?
                .into_iter()
                .find(|s| s.channel == channel && s.event.id.to_hex() == id)
                .ok_or("no such message in this team")?;
            match self.status(&state, &s) {
                Status::Withheld { state: st, verdict: Some(v), .. } if st == "refused" && v == verdict => id.to_owned(),
                _ => return Err("only a Refused verdict with that id can be accepted".into()),
            }
        };
        state.accepted.insert(subject, verdict.into());
        self.save(&state)
    }

    // ---- git -----------------------------------------------------------------------------

    pub fn repo_url(&self, team: &Team) -> Result<String> {
        if team.open {
            return Err("an open channel has no repo".into());
        }
        Ok(format!("{}/git/{}/{}", http_base(&self.relay)?, team.creator, team.repo()))
    }
    /// Git with no global/system config and no prompts; the NIP-98 header goes only to `auth`.
    fn git(&self, dir: &Path, auth: Option<&str>, args: &[&str]) -> Result<std::process::Output> {
        let mut cmd = Command::new("git");
        cmd.env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .arg("-C")
            .arg(dir);
        if let Some(url) = auth {
            cmd.env("GIT_CONFIG_COUNT", "1")
                .env("GIT_CONFIG_KEY_0", format!("http.{url}.extraHeader"))
                .env("GIT_CONFIG_VALUE_0", format!("Authorization: {}", nip98(&self.keys, url, HttpMethod::POST)?));
        }
        Ok(cmd.args(args).output()?)
    }
    /// Stdout of a git command that must succeed.
    fn git_out(&self, dir: &Path, auth: Option<&str>, args: &[&str]) -> Result<Vec<u8>> {
        let out = self.git(dir, auth, args)?;
        if !out.status.success() {
            return Err(format!("git {}: {}", args[0], display_text(String::from_utf8_lossy(&out.stderr).trim())).into());
        }
        Ok(out.stdout)
    }
    fn git_ok(&self, dir: &Path, auth: Option<&str>, args: &[&str]) -> Result<String> {
        Ok(String::from_utf8_lossy(&self.git_out(dir, auth, args)?).trim().to_owned())
    }
    fn worktree(&self, team: &Team, dir: &Path) -> Result<String> {
        let url = self.repo_url(team)?;
        if self.git_ok(dir, None, &["remote", "get-url", "origin"])? != url {
            return Err("this directory is not a clone of that team's repo (origin differs)".into());
        }
        Ok(url)
    }

    /// Clone = init + origin + a screened pull of the default branch.
    pub async fn clone_repo(&self, team: &str, dir: Option<&str>) -> Result<String> {
        let t = self.load()?.resolve(team)?.clone();
        let url = self.repo_url(&t)?;
        let dir = PathBuf::from(dir.unwrap_or(&t.name));
        if dir.exists() {
            return Err("target directory already exists".into());
        }
        fs::create_dir_all(&dir)?;
        let cloned = async {
            self.git_ok(&dir, None, &["init", "-q"])?;
            self.git_ok(&dir, None, &["remote", "add", "origin", &url])?;
            let head = self.git_ok(&dir, Some(&url), &["ls-remote", "--symref", &url, "HEAD"])?;
            let Some(branch) = head
                .lines()
                .find_map(|l| l.strip_prefix("ref: refs/heads/").and_then(|r| r.split('\t').next()))
                .map(str::to_owned)
            else {
                return Ok(format!("cloned an empty repo into {}", display_text(&dir.display().to_string())));
            };
            self.pull_in(&t, &dir, &branch).await
        }
        .await;
        // A clone that fails half-way leaves nothing behind.
        if cloned.is_err() {
            let _ = fs::remove_dir_all(&dir);
        }
        cloned
    }
    pub async fn pull(&self, team: &str, branch: Option<&str>) -> Result<String> {
        let t = self.load()?.resolve(team)?.clone();
        let dir = std::env::current_dir()?;
        let branch = match branch {
            Some(b) => b.to_owned(),
            None => self.git_ok(&dir, None, &["symbolic-ref", "--short", "HEAD"])?,
        };
        self.pull_in(&t, &dir, &branch).await
    }
    /// Fetch into the quarantine repo, require every new commit to pass review, then move the
    /// passed tip to `origin/<branch>` and fast-forward.
    async fn pull_in(&self, t: &Team, dir: &Path, branch: &str) -> Result<String> {
        let url = self.worktree(t, dir)?;
        let q = self.path(&format!("quarantine/{}.git", t.repo()));
        if !q.exists() {
            self.git_ok(&self.path("quarantine"), None, &["init", "--bare", "-q", &q.to_string_lossy()])?;
        }
        let shown = display_text(branch);
        let qref = format!("refs/quarantine/{branch}");
        self.git_ok(&q, Some(&url), &["fetch", "-q", "--no-tags", &url, &format!("+refs/heads/{branch}:{qref}")])?;
        let tip = self.git_ok(&q, None, &["rev-parse", &format!("{qref}^{{commit}}")])?;
        let origin = format!("refs/remotes/origin/{branch}");
        let base = self.git_ok(dir, None, &["rev-parse", "--verify", "-q", &format!("{origin}^{{commit}}")]).ok();
        if base.as_deref() == Some(tip.as_str()) {
            return Ok(format!("{shown} is up to date"));
        }
        if let Some(base) = &base {
            if !self.git(&q, None, &["merge-base", "--is-ancestor", base, &tip])?.status.success() {
                return Err(format!("origin/{shown} was rewritten; refusing (start a new branch from the last passed commit)").into());
            }
        }
        let range = match &base {
            Some(b) => vec!["rev-list".to_owned(), "--reverse".into(), tip.clone(), format!("^{b}")],
            None => vec!["rev-list".to_owned(), "--reverse".into(), tip.clone()],
        };
        let commits = self.git_ok(&q, None, &range.iter().map(String::as_str).collect::<Vec<_>>())?;
        let commits: Vec<&str> = commits.lines().filter(|l| !l.is_empty()).collect();
        let client = self.connect().await?;
        let mut failure = None;
        let (mut i, mut waits) = (0, 0);
        // The lock is taken per commit: each verdict is saved as it arrives, and nothing waits
        // behind the rate-limit sleep.
        while let Some(c) = commits.get(i) {
            let screened = {
                let _lock = self.lock()?;
                let mut state = self.load()?;
                let screened = self.screen_commit(&client, &mut state, t, c).await;
                self.save(&state)?;
                screened
            };
            match screened {
                Ok(true) => (i, waits) = (i + 1, 0),
                // More than 10 new commits in a minute: wait for the reviewer's window.
                Ok(false) if waits < 10 && self.sync_deadline.is_none() => {
                    waits += 1;
                    maxplayer_core::opline!("reviewer rate limit (10 commits a minute): waiting a minute");
                    tokio::time::sleep(Duration::from_secs(61)).await;
                }
                Ok(false) => {
                    failure = Some(format!("commit {}: reviewer rate limit; pull again in a minute", short(c)).into());
                    break;
                }
                Err(e) => {
                    failure = Some(e);
                    break;
                }
            }
        }
        client.shutdown().await;
        if let Some(e) = failure {
            return Err(e);
        }
        // The screened oid itself, never the quarantine ref: a concurrent pull may have moved it.
        self.git_ok(dir, None, &["fetch", "-q", "--no-tags", &q.to_string_lossy(), &format!("+{tip}:{origin}")])?;
        let current = self.git_ok(dir, None, &["symbolic-ref", "--short", "HEAD"]).unwrap_or_default();
        let has_head = self.git(dir, None, &["rev-parse", "--verify", "-q", "HEAD"])?.status.success();
        if !has_head {
            self.git_ok(dir, None, &["checkout", "-q", "-B", branch, &origin])?;
        } else if current == branch {
            if !self.git(dir, None, &["merge", "--ff-only", "-q", &origin])?.status.success() {
                return Ok(format!("{} passed review; origin/{shown} updated; your {shown} has local commits: rebase onto origin/{shown}", commits.len()));
            }
        }
        Ok(format!("{} new commit(s) passed review; origin/{shown} at {}", commits.len(), short(&tip)))
    }
    /// Ok(false): the reviewer's rate limit; screen it again after a minute.
    async fn screen_commit(&self, client: &Client, state: &mut State, t: &Team, commit: &str) -> Result<bool> {
        if !self.config.review.enabled(maxplayer_core::kinds::TEAM_COMMIT_SUBJECT_KIND, "")? {
            return Ok(true);
        }
        let request = review::Request::commit(&t.repo(), &t.creator, commit).map_err(|e| e.to_string())?;
        let key = request.subject.event.clone();
        // A cached verdict that no longer verifies (say, a new reviewer key) is asked for again.
        let cached = state.commit_verdicts.get(&key).filter(|v| review::decide(&self.config, &self.relay, v, &request.subject, None).is_ok());
        let verdict = match cached {
            Some(v) => v.clone(),
            None => match self.review(client, state, &request, "").await {
                Outcome::Verdict(Some(v)) => {
                    state.commit_verdicts.insert(key.clone(), v.clone());
                    v
                }
                Outcome::Verdict(None) => return Ok(true),
                Outcome::Final(e) => return Err(format!("commit {}: {}", short(commit), display_text(&e)).into()),
                Outcome::RateLimited => return Ok(false),
                Outcome::Retry => return Err(format!("commit {}: review unavailable; pull again later", short(commit)).into()),
            },
        };
        let accepted = state.accepted.get(&key).map(String::as_str);
        match review::decide(&self.config, &self.relay, &verdict, &request.subject, accepted)? {
            Decision::Passed => Ok(true),
            Decision::Refused { unsafe_ppm } => Err(format!(
                "commit {commit} withheld: unsafe {unsafe_ppm} ppm >= threshold {} ppm; verdict {}; `accept-verdict {} {commit} {}` overrides",
                self.config.review.reject_at_or_above_ppm, verdict.id, display_text(&t.name), verdict.id
            )
            .into()),
            Decision::Error(code) => Err(format!("commit {}: review error {code}", short(commit)).into()),
        }
    }

    /// Push after refusing what the reviewer cannot read: binary/NUL/non-UTF-8 blobs, NUL or
    /// non-UTF-8 commit text, symlinks and submodules.
    pub fn push(&self, team: &str, branch: Option<&str>) -> Result<String> {
        let t = self.load()?.resolve(team)?.clone();
        self.push_in(&t, &std::env::current_dir()?, branch)
    }
    fn push_in(&self, t: &Team, dir: &Path, branch: Option<&str>) -> Result<String> {
        let dir = dir.to_path_buf();
        let url = self.worktree(t, &dir)?;
        let branch = match branch {
            Some(b) => b.to_owned(),
            None => self.git_ok(&dir, None, &["symbolic-ref", "--short", "HEAD"])?,
        };
        let head = self.git_ok(&dir, None, &["rev-parse", &format!("refs/heads/{branch}^{{commit}}")])?;
        let origin = format!("refs/remotes/origin/{branch}");
        let base = self.git_ok(&dir, None, &["rev-parse", "--verify", "-q", &origin]).ok();
        let mut args = vec!["rev-list".to_owned(), head.clone()];
        if let Some(b) = &base {
            args.push(format!("^{b}"));
        }
        let commits = self.git_ok(&dir, None, &args.iter().map(String::as_str).collect::<Vec<_>>())?;
        for c in commits.lines().filter(|l| !l.is_empty()) {
            self.check_pushable(&dir, c)?;
        }
        self.git_ok(&dir, Some(&url), &["push", "-q", &url, &format!("{head}:refs/heads/{branch}")])?;
        self.git_ok(&dir, None, &["update-ref", &origin, &head])?;
        Ok(format!("pushed {} at {}", display_text(&branch), short(&head)))
    }
    fn check_pushable(&self, dir: &Path, commit: &str) -> Result<()> {
        let refuse = |why: &str| -> Result<()> { Err(format!("commit {} not pushed: {why}", short(commit)).into()) };
        let raw = self.git_out(dir, None, &["cat-file", "commit", commit])?;
        if raw.contains(&0) || std::str::from_utf8(&raw).is_err() {
            return refuse("commit header or message has NUL or non-UTF-8 bytes");
        }
        let out = self.git_out(dir, None, &["diff-tree", "-r", "-z", "--raw", "--root", "-m", "--no-commit-id", commit])?;
        let fields: Vec<&[u8]> = out.split(|b| *b == 0).collect();
        let mut i = 0;
        while i + 1 < fields.len() {
            let meta = std::str::from_utf8(fields[i]).unwrap_or("");
            let path = fields[i + 1];
            i += 2;
            let parts: Vec<&str> = meta.trim_start_matches(':').split(' ').collect();
            if parts.len() < 5 {
                continue;
            }
            if std::str::from_utf8(path).is_err() {
                return refuse("non-UTF-8 path");
            }
            match parts[1] {
                "120000" => return refuse("symlinks are not supported"),
                "160000" => return refuse("submodules are not supported"),
                "000000" => continue,
                _ => {}
            }
            let blob = self.git_out(dir, None, &["cat-file", "blob", parts[3]])?;
            if blob.contains(&0) || std::str::from_utf8(&blob).is_err() {
                return refuse(&format!("{} is binary or not UTF-8", display_text(&String::from_utf8_lossy(path))));
            }
        }
        Ok(())
    }
}

pub fn validate_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.chars().count() > 64
        || !name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        || name.starts_with('.')
    {
        return Err("team names are 1–64 characters of letters, digits, '-', '_' or '.'".into());
    }
    Ok(())
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support;

#[cfg(test)]
mod tests;
