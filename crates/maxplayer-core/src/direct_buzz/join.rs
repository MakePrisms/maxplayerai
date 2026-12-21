//! Locally approved hosted communities. The marketplace message can
//! supply a bearer code, never an endpoint, hook, stream, consent or identity.
use super::{
    Stream,
    identity::{self, Credentials},
    runtime::{self, Result, Seller},
};
use crate::seller_node::signer::SignerHandle;
use futures_util::{StreamExt, stream::FuturesUnordered};
use nostr_sdk::{
    prelude::{Event, Keys, PublicKey, Timestamp},
    secp256k1::{Message, Secp256k1, schnorr::Signature},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::OpenOptions,
    io::{Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::sync::mpsc;
use uuid::Uuid;

mod auto;
#[cfg(target_os = "linux")]
pub use runtime::trial::SandboxAction;

/// Configure an existing manual approval; never enroll or modify a seller here.
#[cfg(target_os = "linux")]
pub fn sandbox(home: &Path, slug: &str, action: SandboxAction, out: &mut dyn Write) -> Result<()> {
    identity::host(slug)?;
    runtime::trial::configure(home, slug, action, out, || {
        let seller = crate::seller_node::signer::existing_public_key(home).map_err(|_| INVALID)?;
        let mut found = None;
        for slot in slots() {
            if !home.join(&slot).try_exists().map_err(|_| INVALID)? {
                continue;
            }
            let bytes = private_file(home, &slot)?;
            let a: Approval = serde_json::from_slice(&bytes).map_err(|_| INVALID)?;
            if a.community != slug {
                continue;
            }
            if found.is_some() || a.hook == "sandbox:opencode" {
                return Err("expected exactly one manual hook approval for this community");
            }
            a.validate(home, seller)?;
            if !Ledger::open(home, &a)?.joined()? {
                return Err("approved stream not joined");
            }
            let owner = a.credentials.grant.owner;
            let vault = saved(home)?;
            if vault.seller != a.seller || vault.grant.owner != owner {
                return Err(INVALID);
            }
            found = Some(runtime::trial::control::Binding {
                approval: bytes,
                seller: a.seller,
                relay_key: a.relay_key,
                channel: a.channel,
                policy_version: a.policy_version,
                owner,
                handle: a.handle,
            });
        }
        found.ok_or("no manual approval for this community")
    })
}
pub use auto::{leave, status};
const INVALID: &str = "invalid Buzz approval";
const FAILED: &str = "Buzz enrollment unconfirmed";
const ENROLLMENT: &str = "buzz-enrollment.json";
const FILE: &str = "buzz-approval.json";
// Bounded slot scan: no directory traversal or user-controlled filenames.
// The first slot remains readable by RC2.
const MAX_COMMUNITIES: usize = 16;
fn slots() -> impl Iterator<Item = String> {
    std::iter::once(FILE.to_owned())
        .chain((2..=MAX_COMMUNITIES).map(|n| format!("buzz-approval-{n}.json")))
}
const TTL: u64 = 900;
fn now() -> u64 {
    Timestamp::now().as_secs()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    #[serde(rename = "type")]
    kind: String,
    seller: String,
    link: String,
    expires: u64,
}

pub(crate) struct Invite {
    slug: String,
    code: String,
    expires: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Forward {
    #[serde(rename = "type")]
    kind: String,
    packet: Event,
}

// Runs inside the signer actor; no seller key or unrelated DM leaves it.
pub(crate) fn decode(keys: &Keys, event: &Event, time: u64) -> Option<Invite> {
    if event.content.len() > 16384 {
        return None;
    }
    let rumor = crate::private_content::transport::authenticated_rumor(keys, event).ok()?;
    // The website service only wraps ciphertext. Independently authenticate
    // both layers for this seller. Never dispatch an embedded payment or job.
    let rumor = if let Ok(forward) = serde_json::from_str::<Forward>(&rumor.content) {
        let at = rumor.created_at.as_secs();
        if forward.kind != "maxplayer.buzz.forward.v1"
            || rumor.id.is_none()
            || at > time.saturating_add(30)
            || at.checked_add(TTL)? <= time
            || forward.packet.content.len() > 4096
        {
            return None;
        }
        crate::private_content::transport::authenticated_rumor(keys, &forward.packet).ok()?
    } else {
        rumor
    };
    // Only the original browser request sets the expiry; no recursive unwrap.
    let created = rumor.created_at.as_secs();
    let r: Request = serde_json::from_str(&rumor.content).ok()?;
    if rumor.id.is_none()
        || r.kind != "maxplayer.buzz.invite.v1"
        || r.seller != keys.public_key().to_hex()
        || created > time.saturating_add(30)
        || r.expires != created.checked_add(TTL)?
        || r.expires <= time
    {
        return None;
    }
    parse_link(&r.link, r.expires)
}

fn parse_link(link: &str, expires: u64) -> Option<Invite> {
    let (slug, code) = link
        .strip_prefix("https://")?
        .split_once(".communities.buzz.xyz/invite/")?;
    identity::host(slug).ok()?;
    let token = code.strip_prefix("v2.")?;
    if token.len() != 43
        || !token
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))
    {
        return None;
    }
    Some(Invite {
        slug: slug.into(),
        code: code.into(),
        expires,
    })
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Approval {
    seller: String,
    community: String,
    relay_key: String,
    channel: String,
    handle: String,
    hook: String,
    policy_version: String,
    age_confirmed: bool,
    #[serde(default)]
    unrestricted: bool,
    thread_memory: bool,
    credentials: Credentials,
    owner_signature: OwnerProof,
}

// The restricted format is a bare signature. Desktop emits a complete
// four-string NIP-OA tag. Never infer a broader scope by retrying verification.
#[derive(Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub(super) enum OwnerProof {
    Restricted(String),
    Desktop([String; 4]),
}

impl OwnerProof {
    pub(super) fn check_mode(&self, unrestricted: bool) -> Result<()> {
        if matches!(self, Self::Desktop(_)) != unrestricted {
            return Err("owner proof must match --allow-unrestricted-owner (Desktop proof only)");
        }
        Ok(())
    }

    pub(super) fn tag(&self, owner: &str) -> Value {
        match self {
            Self::Restricted(sig) => json!(["auth", owner, "kind=27235", sig]),
            Self::Desktop(tag) => json!(tag),
        }
    }

    pub(super) fn verify(&self, owner: PublicKey, seller: PublicKey) -> Result<()> {
        let (conditions, signature) = match self {
            Self::Restricted(sig) => ("kind=27235", sig),
            Self::Desktop([name, key, scope, sig])
                if name == "auth" && key == &owner.to_hex() && scope.is_empty() =>
            {
                ("", sig)
            }
            _ => return Err(INVALID),
        };
        if owner == seller {
            return Err(INVALID);
        }
        let sig: Signature = signature.parse().map_err(|_| INVALID)?;
        Secp256k1::verification_only()
            .verify_schnorr(
                &sig,
                &owner_message(seller, conditions),
                &owner.xonly().map_err(|_| INVALID)?,
            )
            .map_err(|_| INVALID)
    }
}
fn owner_message(seller: PublicKey, conditions: &str) -> Message {
    Message::from_digest(
        Sha256::digest(format!("nostr:agent-auth:{}:{conditions}", seller.to_hex())).into(),
    )
}

struct Consent<'a> {
    community: &'a str,
    policy_version: &'a str,
    age_confirmed: bool,
}

impl Approval {
    fn consent(&self) -> Consent<'_> {
        Consent {
            community: &self.community,
            policy_version: &self.policy_version,
            age_confirmed: self.age_confirmed,
        }
    }
    fn validate(&self, home: &Path, seller: PublicKey) -> Result<Seller> {
        identity::host(&self.community)?;
        PublicKey::from_hex(&self.relay_key).map_err(|_| INVALID)?;
        self.credentials.validate(seller)?;
        let owner = PublicKey::from_hex(&self.credentials.grant.owner).map_err(|_| INVALID)?;
        if !self.age_confirmed
            || self.seller != seller.to_hex()
            || self.policy_version.len() != 64
            || !self.policy_version.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err(INVALID);
        }
        self.owner_signature.check_mode(self.unrestricted)?;
        self.owner_signature.verify(owner, seller)?;
        Stream::new(
            seller,
            Uuid::parse_str(&self.channel).map_err(|_| INVALID)?,
            &self.handle,
        )
        .ok_or(INVALID)?;
        #[cfg(target_os = "linux")]
        if self.hook == "sandbox:opencode" {
            if self.thread_memory {
                return Err(INVALID);
            }
            return Seller::sandbox(
                home,
                &self.seller,
                &self.community,
                &self.relay_key,
                &self.policy_version,
                &self.channel,
                &self.handle,
            );
        }
        let seller = Seller::from_home(
            home.to_owned(),
            &self.hook,
            self.channel.clone(),
            self.handle.clone(),
        )?
        .with_thread_memory(self.thread_memory);
        Ok(seller)
    }
}

/// Explicit operator action, separate from accepting terms or joining.
/// Reserve the output before making a potentially irreversible request.
pub async fn enroll(
    home: &Path,
    seller: &str,
    owner: &str,
    input: &[u8],
    unrestricted: bool,
) -> Result<()> {
    let signer = crate::seller_node::signer::existing(home).map_err(|_| INVALID)?;
    if signer.public_key_hex() != seller {
        return Err(INVALID);
    }
    let request = identity::Enrollment::prepare(input, owner, &signer, unrestricted).await?;
    let path = home.join(ENROLLMENT);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|_| "cannot create buzz-enrollment.json; never overwrites")?;
    // After dispatch, never assume the grant was not issued, even after
    // an HTTP error. Keep the reservation to prevent a blind second exchange.
    let vault = request.exchange().await.map_err(|_| "enrollment uncertain; inspect --home/buzz-enrollment.json and check Builderlab grant state before retrying")?;
    file.write_all(&vault)
        .and_then(|_| file.sync_all())
        .map_err(|_| "grant issued but could not save --home/buzz-enrollment.json")
}

fn saved(home: &Path) -> Result<Vault> {
    let input = private_file(home, ENROLLMENT)
        .map_err(|_| "expected private buzz-enrollment.json in seller home")?;
    serde_json::from_slice(&input)
        .map_err(|_| "invalid or incomplete buzz-enrollment.json; check grant state")
}

impl Vault {
    fn credentials(self) -> Credentials {
        Credentials {
            seller: self.seller,
            grant: self.grant,
        }
    }
}

/// The owner proof is not needed for relay operations and never reaches the runtime.
pub async fn run_saved(
    home: &Path,
    community: &str,
    relay_key: &str,
    listener: Option<Seller>,
    out: &mut dyn Write,
) -> Result<()> {
    let signer = crate::seller_node::signer::existing(home).map_err(|_| INVALID)?;
    runtime::run_signed(
        community,
        relay_key,
        &saved(home)?.credentials(),
        signer,
        listener,
        out,
    )
    .await
}

/// Direct operator invite. No hook, listener or daemon approval is created.
pub struct DirectJoin<'a> {
    pub home: &'a Path,
    pub seller: &'a str,
    pub community: &'a str,
    pub relay_key: &'a str,
    pub policy_version: &'a str,
    pub age_confirmed: bool,
    pub unrestricted: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum JoinOutcome {
    Claimed,
    PreviouslyRecorded,
}

impl DirectJoin<'_> {
    pub async fn claim(&self, input: &[u8]) -> Result<JoinOutcome> {
        let host = identity::host(self.community)?;
        let link = std::str::from_utf8(input).map_err(|_| INVALID)?.trim();
        let i = parse_link(link, now() + TTL).ok_or("expected a hosted Buzz v2 invitation")?;
        if i.slug != self.community
            || !self.age_confirmed
            || self.policy_version.len() != 64
            || !self.policy_version.bytes().all(|b| b.is_ascii_hexdigit())
            || PublicKey::from_hex(self.relay_key)
                .map_err(|_| INVALID)?
                .to_hex()
                != self.relay_key
        {
            return Err(INVALID);
        }
        let signer = crate::seller_node::signer::existing(self.home).map_err(|_| INVALID)?;
        if signer.public_key_hex() != self.seller {
            return Err(INVALID);
        }
        let seller = PublicKey::from_hex(self.seller).map_err(|_| INVALID)?;
        let vault = saved(self.home)?;
        let proof = vault.owner_signature.clone();
        proof.check_mode(self.unrestricted)?;
        proof.verify(
            PublicKey::from_hex(&vault.grant.owner).map_err(|_| INVALID)?,
            seller,
        )?;
        let credentials = vault.credentials();
        credentials.validate(seller)?;
        let ledger = Ledger::open_scope(
            self.home,
            self.seller,
            self.community,
            self.relay_key,
            &credentials.seller,
        )?;
        if ledger.joined()? {
            return Ok(JoinOutcome::PreviouslyRecorded);
        }
        let api = Hosted {
            client: identity::client()?,
            host,
            community: self.community,
            grant: &credentials.grant,
            proof: &proof,
            signer: &signer,
        };
        api.check_grant().await?;
        let digest=ledger.reserve(&i,now())?.ok_or("invite already attempted or recent join; check membership before requesting a fresh invite")?;
        let consent = Consent {
            community: self.community,
            policy_version: self.policy_version,
            age_confirmed: self.age_confirmed,
        };
        redeem(&api, consent, &i).await?;
        ledger.confirm(&digest)?;
        Ok(JoinOutcome::Claimed)
    }
}

// One-time setup from the operator's vault. Never persist the owner's secret.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Vault {
    owner_signature: OwnerProof,
    seller: String,
    grant: identity::Grant,
}

/// Scope a vault grant to an approved local seller, hook, stream and exact terms.
pub struct Setup {
    pub home: PathBuf,
    pub community: String,
    pub relay_key: String,
    pub channel: String,
    pub handle: String,
    pub hook: String,
    pub policy_version: String,
    pub thread_memory: bool,
    pub seller: String,
    pub age_confirmed: bool,
    pub unrestricted: bool,
}
impl Setup {
    pub fn install_saved(self) -> Result<()> {
        let data = private_file(&self.home, ENROLLMENT)?;
        self.install(&data)
    }
    pub fn install(self, input: &[u8]) -> Result<()> {
        let vault: Vault = serde_json::from_slice(input).map_err(|_| INVALID)?;
        let seller =
            crate::seller_node::signer::existing_public_key(&self.home).map_err(|_| INVALID)?;
        let approval = Approval {
            seller: self.seller,
            community: self.community,
            relay_key: self.relay_key,
            channel: self.channel,
            handle: self.handle,
            hook: self.hook,
            policy_version: self.policy_version,
            age_confirmed: self.age_confirmed,
            unrestricted: self.unrestricted,
            thread_memory: self.thread_memory,
            credentials: Credentials {
                seller: vault.seller,
                grant: vault.grant,
            },
            owner_signature: vault.owner_signature,
        };
        approval.validate(&self.home, seller)?;
        let data = serde_json::to_vec(&approval).map_err(|_| INVALID)?;
        if data.len() > 32768 {
            return Err(INVALID);
        }
        // Serialize allocation even if a previous slot was removed.
        let lock = std::fs::File::open(&self.home).map_err(|_| INVALID)?;
        lock.try_lock()
            .map_err(|_| "could not lock approval directory")?;
        let mut free = None;
        for name in slots() {
            match self.home.join(&name).symlink_metadata() {
                Ok(_) => {
                    if read_approval(&self.home, &name)?.community == approval.community {
                        return Err(
                            "community already approved; stop the seller before replacing its approval",
                        );
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    free.get_or_insert(name);
                }
                Err(_) => return Err(INVALID),
            }
        }
        let name = free.ok_or("maximum of 16 approved Buzz communities reached")?;
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(self.home.join(name))
            .map_err(|_| "could not create approval; never overwrites an existing file")?;
        file.write_all(&data)
            .and_then(|_| file.sync_all())
            .map_err(|_| "could not save approval")
    }
}

enum Step {
    Policy,
    Accept,
    Claim,
}
impl Step {
    fn response_limit(&self) -> usize {
        match self {
            // Hosted policies include full terms and privacy documents.
            Self::Policy => 256 * 1024,
            Self::Accept | Self::Claim => 64 * 1024,
        }
    }

    fn append_response(&self, bytes: &mut Vec<u8>, chunk: &[u8]) -> Result<()> {
        if bytes.len().saturating_add(chunk.len()) > self.response_limit() {
            return Err(FAILED);
        }
        bytes.extend_from_slice(chunk);
        Ok(())
    }

    fn path(&self) -> &'static str {
        match self {
            Self::Policy => "join-policy",
            Self::Accept => "invites/accept-policy",
            Self::Claim => "invites/claim",
        }
    }
}
trait Api {
    async fn check_grant(&self) -> Result<()>;
    async fn request(&self, step: Step, body: Option<Value>) -> Result<Value>;
}
struct Hosted<'a> {
    client: reqwest::Client,
    host: String,
    community: &'a str,
    grant: &'a identity::Grant,
    proof: &'a OwnerProof,
    signer: &'a SignerHandle,
}
impl Api for Hosted<'_> {
    async fn check_grant(&self) -> Result<()> {
        identity::mint(self.signer, self.grant, self.community)
            .await
            .map(|_| ())
    }
    async fn request(&self, step: Step, body: Option<Value>) -> Result<Value> {
        let url = format!("https://{}/api/{}", self.host, step.path());
        let mut req = self.client.get(&url);
        if let Some(data) = body {
            let body = data.to_string();
            req = self
                .client
                .post(&url)
                .header("Content-Type", "application/json");
            if matches!(step, Step::Claim) {
                let tag = self.proof.tag(&self.grant.owner);
                req = req
                    .header(
                        "Authorization",
                        identity::claim(self.signer, self.community, &body).await?,
                    )
                    .header("x-auth-tag", tag.to_string());
            }
            req = req.body(body);
        }
        let mut res = req.send().await.map_err(|_| FAILED)?;
        if res.status() != reqwest::StatusCode::OK {
            return Err(FAILED);
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = res.chunk().await.map_err(|_| FAILED)? {
            step.append_response(&mut bytes, &chunk)?;
        }
        serde_json::from_slice(&bytes).map_err(|_| FAILED)
    }
}

async fn redeem(api: &impl Api, a: Consent<'_>, i: &Invite) -> Result<()> {
    redeem_guarded(api, a, i, || Ok(())).await
}

async fn redeem_guarded(
    api: &impl Api,
    a: Consent<'_>,
    i: &Invite,
    before_claim: impl FnOnce() -> Result<()>,
) -> Result<()> {
    if i.slug != a.community || !a.age_confirmed || i.expires <= now() {
        return Err(INVALID);
    }
    let policy = api.request(Step::Policy, None).await?;
    if policy["policy"]["version"] != a.policy_version || i.expires <= now() {
        return Err("Buzz policy changed or request expired; review before joining");
    }
    let accepted = api
        .request(
            Step::Accept,
            Some(json!({"code":i.code,"policy_version":a.policy_version,"age_confirmed":true})),
        )
        .await?;
    let receipt = accepted["receipt"]
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 8192)
        .ok_or(FAILED)?;
    if i.expires <= now() {
        return Err(FAILED);
    }
    before_claim()?;
    let claim = api
        .request(
            Step::Claim,
            Some(json!({"code":i.code,"policy_receipt":receipt})),
        )
        .await?;
    if claim["host"] != identity::host(a.community)?
        || claim["role"] != "member"
        || !matches!(claim["status"].as_str(), Some("joined" | "already_member"))
    {
        return Err(FAILED);
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn pilot_listener(home: &Path, slot: &str, bytes: &[u8], a: &Approval) -> Result<Option<Seller>> {
    if !runtime::trial::selected(home, &a.community)? {
        return Ok(None);
    }
    // Only after validating the existing manual approval, and never on a
    // pending invitation, automatic enrollment or native sandbox approval.
    if a.hook == "sandbox:opencode" || !Ledger::open(home, a)?.joined()? {
        return Err(INVALID);
    }
    Seller::sandbox(
        home,
        &a.seller,
        &a.community,
        &a.relay_key,
        &a.policy_version,
        &a.channel,
        &a.handle,
    )?
    .pin_pilot(slot, bytes, &a.credentials.grant.owner)
    .map(Some)
}

fn read_approval(home: &Path, name: &str) -> Result<Approval> {
    serde_json::from_slice(&private_file(home, name)?).map_err(|_| INVALID)
}

pub(super) fn private_file(home: &Path, name: &str) -> Result<Vec<u8>> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(home.join(name))
        .map_err(|_| INVALID)?;
    let meta = f.metadata().map_err(|_| INVALID)?;
    // SAFETY: geteuid has no arguments or preconditions.
    if !meta.is_file()
        || meta.mode() & 0o077 != 0
        || meta.uid() != unsafe { libc::geteuid() }
        || meta.len() > 32768
    {
        return Err(INVALID);
    }
    let mut buf = Vec::new();
    f.take(32769).read_to_end(&mut buf).map_err(|_| INVALID)?;
    if buf.len() > 32768 {
        return Err(INVALID);
    }
    Ok(buf)
}

// Persist no link or credential. Reserve before the first network side
// effect; a lost claim response requires a fresh invite, never a blind retry.
struct Ledger {
    db: rusqlite::Connection,
    scope: String,
}
impl Ledger {
    fn open(home: &Path, a: &Approval) -> Result<Self> {
        Self::open_scope(
            home,
            &a.seller,
            &a.community,
            &a.relay_key,
            &a.credentials.seller,
        )
    }
    fn open_scope(
        home: &Path,
        seller: &str,
        community: &str,
        relay_key: &str,
        agent: &str,
    ) -> Result<Self> {
        let db = rusqlite::Connection::open(home.join("buzz-joins.sqlite3")).map_err(|_| FAILED)?;
        db.busy_timeout(Duration::ZERO).map_err(|_| FAILED)?;
        db.execute_batch("CREATE TABLE IF NOT EXISTS joins(scope TEXT, digest TEXT, ts INTEGER, joined INTEGER DEFAULT 0, PRIMARY KEY(scope,digest))").map_err(|_|FAILED)?;
        Ok(Self {
            db,
            scope: format!("{}:{}:{}:{}", seller, community, relay_key, agent),
        })
    }
    fn joined(&self) -> Result<bool> {
        self.db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM joins WHERE scope=?1 AND joined=1)",
                [&self.scope],
                |r| r.get(0),
            )
            .map_err(|_| FAILED)
    }
    fn reserve(&self, i: &Invite, time: u64) -> Result<Option<String>> {
        let digest = hex::encode(Sha256::digest(i.code.as_bytes()));
        let n=self.db.execute("INSERT OR IGNORE INTO joins(scope,digest,ts)
            SELECT ?1,?2,?3 WHERE NOT EXISTS(SELECT 1 FROM joins WHERE scope=?1 AND (joined=1 OR ts>?4))",
            rusqlite::params![self.scope,digest,time,time.saturating_sub(60)]).map_err(|_|FAILED)?;
        Ok((n == 1).then_some(digest))
    }
    fn confirm(&self, digest: &str) -> Result<()> {
        if self
            .db
            .execute(
                "UPDATE joins SET joined=1 WHERE scope=?1 AND digest=?2",
                [&self.scope, digest],
            )
            .map_err(|_| FAILED)?
            != 1
        {
            return Err(FAILED);
        }
        Ok(())
    }
}

pub(crate) struct Queue {
    announced: std::cell::Cell<bool>,
    listed: std::rc::Rc<std::cell::Cell<bool>>,
    pub(crate) tx: mpsc::Sender<Event>,
    task: std::cell::RefCell<Option<tokio::task::JoinHandle<()>>>,
}

impl Queue {
    pub(crate) fn mark_announced(&self, accepting: bool) {
        self.announced.set(accepting);
    }
    pub(crate) fn listing_changed(&self) -> bool {
        self.accepting_invites() != self.announced.get()
    }
    pub(crate) fn accepting_invites(&self) -> bool {
        self.listed.get() && !self.tx.is_closed() && self.tx.capacity() > 0
    }
    // The listener drops its receiver after enrollment, so closing tx is
    // insufficient. Stop it before the daemon drains outstanding payments.
    pub(crate) async fn stop(&self) {
        self.listed.set(false);
        let task = self.task.borrow_mut().take();
        if let Some(task) = task {
            task.abort();
            if tokio::time::timeout(Duration::from_secs(2), task)
                .await
                .is_err()
            {
                eprintln!("seller buzz: worker did not stop within the shutdown deadline");
            }
        }
    }
}

impl Drop for Queue {
    fn drop(&mut self) {
        if let Some(task) = self.task.get_mut().take() {
            task.abort();
        }
    }
}

/// Called inside the daemon's LocalSet. Dropping it cancels the worker too.
pub(crate) fn start(
    home: &crate::home::MaxplayerHome,
    signer: SignerHandle,
    client: nostr_sdk::Client,
    #[cfg(target_os = "linux")] runner: Option<&crate::seller_node::run::SellerNodeRunner>,
) -> Option<Queue> {
    let config = &home.config;
    let home = home.root.clone();
    if !home.join(auto::FILE).try_exists().unwrap_or(true)
        && !slots().any(|name| home.join(name).try_exists().unwrap_or(true))
    {
        return None;
    }
    if !config.review.buzz_messages {
        eprintln!(
            "seller buzz disabled: review the screening disclosure and set [review] buzz_messages = true"
        );
        return None;
    }
    let gate = runtime::Gate::new(config.clone(), client);
    #[cfg(target_os = "linux")]
    let gate = if let Some(runner) = runner {
        gate.with_runner(runner)
    } else {
        gate
    };
    let (tx, rx) = mpsc::channel(32);
    let listed = std::rc::Rc::new(std::cell::Cell::new(false));
    let live = listed.clone();
    let task = tokio::task::spawn_local(async move {
        if let Err(reason) = worker(home, signer, rx, gate, live).await {
            eprintln!("seller buzz stopped: {reason}")
        }
    });
    Some(Queue {
        announced: Default::default(),
        listed,
        tx,
        task: std::cell::RefCell::new(Some(task)),
    })
}

async fn await_membership(
    api: &impl Api,
    a: &Approval,
    ledger: &Ledger,
    rx: &mut mpsc::Receiver<Invite>,
) -> Result<()> {
    while let Some(i) = rx.recv().await {
        if i.slug != a.community || i.expires <= now() {
            continue;
        }
        let Some(digest) = ledger.reserve(&i, now())? else {
            continue;
        };
        if api.check_grant().await.is_err() {
            return Err("check Buzz grant before requesting a fresh invite");
        }
        if redeem(api, a.consent(), &i).await.is_err() {
            eprintln!(
                "seller buzz: join not confirmed; check policy and membership before requesting a fresh invitation"
            );
            continue;
        }
        ledger.confirm(&digest)?;
        eprintln!("seller buzz: community membership confirmed; checking stream access");
        break;
    }
    Ok(())
}

async fn worker(
    home: PathBuf,
    signer: SignerHandle,
    mut rx: mpsc::Receiver<Event>,
    gate: runtime::Gate,
    listed: std::rc::Rc<std::cell::Cell<bool>>,
) -> Result<()> {
    let mut routes = std::collections::BTreeMap::new();
    let mut manual_ok = true;
    let workers = FuturesUnordered::new();
    let seller = PublicKey::from_hex(signer.public_key_hex()).map_err(|_| INVALID)?;
    for name in slots() {
        if !home.join(&name).try_exists().unwrap_or(true) {
            continue;
        }
        let Ok((a, bytes)) = private_file(&home, &name).and_then(|bytes| {
            let a: Approval = serde_json::from_slice(&bytes).map_err(|_| INVALID)?;
            a.validate(&home, seller)?;
            Ok((a, bytes))
        }) else {
            manual_ok = false;
            eprintln!("seller buzz: skipping invalid {name}");
            continue;
        };
        let (tx, inbox) = mpsc::channel(4);
        let std::collections::btree_map::Entry::Vacant(entry) = routes.entry(a.community.clone())
        else {
            manual_ok = false;
            eprintln!("seller buzz: skipping duplicate {name}");
            continue;
        };
        entry.insert(tx);
        // Reserve this community even on a broken pilot; never hand it to
        // automatic onboarding or suppress unrelated communities.
        #[cfg(target_os = "linux")]
        let Ok(pilot) = pilot_listener(&home, &name, &bytes, &a) else {
            eprintln!("seller buzz: pilot paused for {name}; no hook fallback");
            continue;
        };
        #[cfg(not(target_os = "linux"))]
        let pilot = {
            drop(bytes);
            None
        };
        let signer = signer.clone();
        let home = home.clone();
        let gate = gate.clone();
        workers.push(async move {
            if let Err(reason) = community(home, signer, a, inbox, gate, pilot).await {
                eprintln!("seller buzz: {name} stopped: {reason}");
            }
        });
    }
    let (tx, inbox) = mpsc::channel(8);
    let configured = home.join(auto::FILE).try_exists().unwrap_or(false);
    if configured && !manual_ok {
        eprintln!(
            "seller buzz: automatic onboarding disabled by invalid or duplicate manual approval"
        );
    }
    let automatic = manual_ok && configured;
    let manual = routes.keys().cloned().collect();
    let auto_signer = signer.clone();
    let manager = async move {
        if automatic {
            auto::run(home, auto_signer, gate, manual, inbox, listed).await;
        }
        Ok::<(), &'static str>(())
    };
    // No detached tasks: aborting the parent drops every listener and retry.
    let listeners = async move {
        let mut workers = workers;
        while workers.next().await.is_some() {}
    };
    tokio::try_join!(
        async {
            listeners.await;
            Ok(())
        },
        manager,
        dispatch(&signer, &mut rx, routes, automatic.then_some(tx))
    )?;
    Ok(())
}

async fn dispatch(
    signer: &SignerHandle,
    rx: &mut mpsc::Receiver<Event>,
    routes: std::collections::BTreeMap<String, mpsc::Sender<Invite>>,
    automatic: Option<mpsc::Sender<Invite>>,
) -> Result<()> {
    while let Some(event) = rx.recv().await {
        if automatic.as_ref().is_none_or(mpsc::Sender::is_closed)
            && routes.values().all(mpsc::Sender::is_closed)
        {
            // Continue serving established sessions without decrypting more wraps.
            rx.close();
            break;
        }
        if let Some(i) = signer.buzz_invite(event).await.map_err(|_| FAILED)?
            && let Some(tx) = routes.get(&i.slug).or(automatic.as_ref())
        {
            let _ = tx.try_send(i);
        }
    }
    Ok(())
}

async fn community(
    home: PathBuf,
    signer: SignerHandle,
    a: Approval,
    mut rx: mpsc::Receiver<Invite>,
    gate: runtime::Gate,
    pilot: Option<Seller>,
) -> Result<()> {
    let seller = PublicKey::from_hex(signer.public_key_hex()).map_err(|_| INVALID)?;
    a.validate(&home, seller)?;
    let host = identity::host(&a.community)?;
    let ledger = Ledger::open(&home, &a)?;
    if !ledger.joined()? {
        if pilot.is_some() {
            return Err(INVALID);
        }
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .timeout(Duration::from_secs(15))
            .build()
            .map_err(|_| FAILED)?;
        let api = Hosted {
            client,
            host,
            community: &a.community,
            grant: &a.credentials.grant,
            proof: &a.owner_signature,
            signer: &signer,
        };
        eprintln!("seller buzz: waiting for an approved community invitation");
        await_membership(&api, &a, &ledger, &mut rx).await?;
        if !ledger.joined()? {
            return Ok(());
        }
    }
    drop(rx);
    drop(ledger);
    let mut wait = 5;
    loop {
        // The route is fixed at startup. Never reselect a hook on reconnect.
        let mut listener = if let Some(p) = &pilot {
            #[cfg(target_os = "linux")]
            p.check_pilot()?;
            p.clone()
        } else {
            a.validate(&home, seller)?
        };
        listener.gate = Some(gate.clone());
        let start = std::time::Instant::now();
        let _ = runtime::run_signed(
            &a.community,
            &a.relay_key,
            &a.credentials,
            signer.clone(),
            Some(listener),
            &mut std::io::stderr(),
        )
        .await;
        eprintln!("seller buzz: stream unavailable; retrying authentication without rejoining");
        if start.elapsed().as_secs() > 300 {
            wait = 5
        }
        tokio::time::sleep(Duration::from_secs(wait)).await;
        wait = (2 * wait).min(300);
    }
}

#[cfg(test)]
mod tests;

/// Verify the external authorization before opening the browser. Never bind
/// a new owner key or persist the short-lived account session.
pub async fn enroll_browser(
    home: &Path,
    seller: &str,
    owner: &str,
    input: &[u8],
    unrestricted: bool,
) -> Result<()> {
    let key = crate::seller_node::signer::existing_public_key(home).map_err(|_| INVALID)?;
    let human = PublicKey::from_hex(owner).map_err(|_| INVALID)?;
    if key.to_hex() != seller || human.to_hex() != owner {
        return Err(INVALID);
    }
    let proof: OwnerProof =
        serde_json::from_slice(input).map_err(|_| "pipe the JSON owner proof only")?;
    proof.check_mode(unrestricted)?;
    proof.verify(human, key)?;
    if home.join(ENROLLMENT).try_exists().map_err(|_| INVALID)? {
        return Err("existing buzz-enrollment.json; inspect grant before retrying");
    }
    let token = super::login::login().await?;
    let input = serde_json::to_vec(
        &json!({"seller":seller,"owner":owner,"owner_signature":proof,"session_token":token}),
    )
    .map_err(|_| INVALID)?;
    enroll(home, seller, owner, &input, unrestricted).await
}

/// Explicitly create a minimal agent profile after verifying signed membership.
pub async fn profile(
    home: &Path,
    seller: &str,
    community: &str,
    relay_key: &str,
    handle: &str,
) -> Result<()> {
    let signer = crate::seller_node::signer::existing(home).map_err(|_| INVALID)?;
    if signer.public_key_hex() != seller {
        return Err(INVALID);
    }
    runtime::profile(
        community,
        relay_key,
        &saved(home)?.credentials(),
        signer,
        handle,
    )
    .await
}
