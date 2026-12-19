//! A single locally approved hosted community. The marketplace message can
//! supply a bearer code, never an endpoint, hook, stream, consent or identity.
use super::{
    Stream,
    identity::{self, Credentials},
    runtime::{self, Result, Seller},
};
use crate::seller_node::signer::SignerHandle;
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

const INVALID: &str = "invalid Buzz approval";
const FAILED: &str = "Buzz enrollment unconfirmed";
const FILE: &str = "buzz-approval.json";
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
    let (slug, code) = r
        .link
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
        expires: r.expires,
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

impl Approval {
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
    let path = home.join("buzz-enrollment.json");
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
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(self.home.join(FILE))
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
    approval: &'a Approval,
    signer: &'a SignerHandle,
}
impl Api for Hosted<'_> {
    async fn check_grant(&self) -> Result<()> {
        identity::mint(
            self.signer,
            &self.approval.credentials.grant,
            &self.approval.community,
        )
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
                let tag = self
                    .approval
                    .owner_signature
                    .tag(&self.approval.credentials.grant.owner);
                req = req
                    .header(
                        "Authorization",
                        identity::claim(self.signer, &self.approval.community, &body).await?,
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

async fn redeem(api: &impl Api, a: &Approval, i: &Invite) -> Result<()> {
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
    let claim = api
        .request(
            Step::Claim,
            Some(json!({"code":i.code,"policy_receipt":receipt})),
        )
        .await?;
    if claim["host"] != identity::host(&a.community)?
        || claim["role"] != "member"
        || !matches!(claim["status"].as_str(), Some("joined" | "already_member"))
    {
        return Err(FAILED);
    }
    Ok(())
}

fn approval(home: &Path) -> Result<Approval> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(home.join(FILE))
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
    serde_json::from_slice(&buf).map_err(|_| INVALID)
}

// Persist no link or credential. Reserve before the first network side
// effect; a lost claim response requires a fresh invite, never a blind retry.
struct Ledger {
    db: rusqlite::Connection,
    scope: String,
}
impl Ledger {
    fn open(home: &Path, a: &Approval) -> Result<Self> {
        let db = rusqlite::Connection::open(home.join("buzz-joins.sqlite3")).map_err(|_| FAILED)?;
        db.busy_timeout(Duration::ZERO).map_err(|_| FAILED)?;
        db.execute_batch("CREATE TABLE IF NOT EXISTS joins(scope TEXT, digest TEXT, ts INTEGER, joined INTEGER DEFAULT 0, PRIMARY KEY(scope,digest))").map_err(|_|FAILED)?;
        Ok(Self {
            db,
            scope: format!(
                "{}:{}:{}:{}",
                a.seller, a.community, a.relay_key, a.credentials.seller
            ),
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
    pub(crate) tx: mpsc::Sender<Event>,
    task: std::cell::RefCell<Option<tokio::task::JoinHandle<()>>>,
}

impl Queue {
    // The listener drops its receiver after enrollment, so closing tx is
    // insufficient. Stop it before the daemon drains outstanding payments.
    pub(crate) async fn stop(&self) {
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
pub(crate) fn start(home: PathBuf, signer: SignerHandle) -> Option<Queue> {
    if !home.join(FILE).try_exists().unwrap_or(true) {
        return None;
    }
    let (tx, rx) = mpsc::channel(32);
    let task = tokio::task::spawn_local(async move {
        if let Err(reason) = worker(home, signer, rx).await {
            eprintln!("seller buzz stopped: {reason}")
        }
    });
    Some(Queue {
        tx,
        task: std::cell::RefCell::new(Some(task)),
    })
}

async fn await_membership(
    api: &impl Api,
    a: &Approval,
    ledger: &Ledger,
    signer: &SignerHandle,
    rx: &mut mpsc::Receiver<Event>,
) -> Result<()> {
    while let Some(event) = rx.recv().await {
        let Some(i) = signer.buzz_invite(event).await.map_err(|_| FAILED)? else {
            continue;
        };
        if i.slug != a.community || i.expires <= now() {
            continue;
        }
        let Some(digest) = ledger.reserve(&i, now())? else {
            continue;
        };
        if api.check_grant().await.is_err() {
            return Err("check Buzz grant before requesting a fresh invite");
        }
        if redeem(api, a, &i).await.is_err() {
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

async fn worker(home: PathBuf, signer: SignerHandle, mut rx: mpsc::Receiver<Event>) -> Result<()> {
    let a = approval(&home)?;
    let seller = PublicKey::from_hex(signer.public_key_hex()).map_err(|_| INVALID)?;
    a.validate(&home, seller)?;
    let host = identity::host(&a.community)?;
    let ledger = Ledger::open(&home, &a)?;
    if !ledger.joined()? {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .timeout(Duration::from_secs(15))
            .build()
            .map_err(|_| FAILED)?;
        let api = Hosted {
            client,
            host,
            approval: &a,
            signer: &signer,
        };
        eprintln!("seller buzz: waiting for an approved community invitation");
        await_membership(&api, &a, &ledger, &signer, &mut rx).await?;
        if !ledger.joined()? {
            return Ok(());
        }
    }
    drop(rx);
    drop(ledger);
    let mut wait = 5;
    loop {
        let listener = a.validate(&home, seller)?;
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
