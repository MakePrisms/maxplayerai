//! Standing authorization is separate from individual approvals. A bearer
//! invite can establish membership only. No chat processing until activation.
use super::*;
use rusqlite::{Connection, params};
use std::{cell::Cell, collections::BTreeSet, rc::Rc};

pub(super) const FILE: &str = "buzz-auto.json";
type Listed = Rc<Cell<bool>>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Policy {
    seller: String,
    handle: String,
    hook: String,
    policy_version: String,
    confirm_18_plus: bool,
    accept_hosted_invites: bool,
    advertise: bool,
    allow_unrestricted_owner: bool,
    max_communities: usize,
    #[serde(default)]
    blocked: BTreeSet<String>,
}

struct State {
    home: PathBuf,
    policy: Policy,
    creds: Credentials,
    proof: OwnerProof,
    signer: SignerHandle,
    gate: runtime::Gate,
}

struct Membership {
    slug: String,
    relay: String,
    joined: u64,
    channel: Option<String>,
}

fn database(home: &Path) -> Result<Connection> {
    let db = Connection::open(home.join("buzz-joins.sqlite3")).map_err(|_| FAILED)?;
    db.busy_timeout(Duration::ZERO).map_err(|_| FAILED)?;
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS auto_memberships(
      seller TEXT NOT NULL, slug TEXT NOT NULL, relay TEXT NOT NULL, joined INTEGER NOT NULL,
      policy TEXT NOT NULL, channel TEXT, disabled INTEGER NOT NULL DEFAULT 0, PRIMARY KEY(seller,slug))",
    )
    .map_err(|_| FAILED)?;
    Ok(db)
}

// Durable before dispatch, independently of the final confirmation transaction.
// A lost response or failure to commit leaves this slug quarantined, even
// for another token, a rotated relay key or a restart.
fn pending(db: &Connection, seller: &str, slug: &str, relay: &str, policy: &str) -> Result<()> {
    db.execute(
        "INSERT INTO auto_memberships(seller,slug,relay,joined,policy) VALUES(?1,?2,?3,0,?4)",
        params![seller, slug, relay, policy],
    )
    .map_err(|_| FAILED)?;
    Ok(())
}

fn activated(value: &str, market: bool) -> Option<String> {
    let id = if market {
        let (generation, id) = value.strip_prefix("market:")?.split_once(':')?;
        nostr_sdk::EventId::from_hex(generation).ok()?;
        id
    } else {
        value
    };
    Some(Uuid::parse_str(id).ok()?.to_string())
}

impl State {
    fn load(home: PathBuf, signer: SignerHandle, gate: runtime::Gate) -> Result<Self> {
        let policy: Policy =
            serde_json::from_slice(&private_file(&home, FILE)?).map_err(|_| INVALID)?;
        let seller = PublicKey::from_hex(signer.public_key_hex()).map_err(|_| INVALID)?;
        if !policy.confirm_18_plus
            || !policy.accept_hosted_invites
            || !policy.advertise
            || policy.seller != seller.to_hex()
            || !(1..=MAX_COMMUNITIES).contains(&policy.max_communities)
            || policy.policy_version.len() != 64
            || !policy.policy_version.bytes().all(|b| b.is_ascii_hexdigit())
            || policy
                .blocked
                .iter()
                .any(|slug| identity::host(slug).is_err())
            || !super::super::valid_handle(&policy.handle)
        {
            return Err(INVALID);
        }
        // Preflight the trusted handler without selecting a live channel.
        Seller::from_home(
            home.clone(),
            &policy.hook,
            String::new(),
            policy.handle.clone(),
        )?;
        let vault = saved(&home)?;
        let proof = vault.owner_signature.clone();
        proof.check_mode(policy.allow_unrestricted_owner)?;
        proof.verify(
            PublicKey::from_hex(&vault.grant.owner).map_err(|_| INVALID)?,
            seller,
        )?;
        let creds = vault.credentials();
        creds.validate(seller)?;
        Ok(Self {
            home,
            policy,
            creds,
            proof,
            signer,
            gate,
        })
    }

    fn saved_memberships(&self) -> Result<Vec<Membership>> {
        let db = database(&self.home)?;
        let mut stmt = db
            .prepare(
                "SELECT slug,relay,joined,channel FROM auto_memberships
          WHERE seller=?1 AND policy=?2 AND disabled=0 ORDER BY joined,slug",
            )
            .map_err(|_| FAILED)?;
        let rows = stmt
            .query_map(
                params![self.policy.seller, self.policy.policy_version],
                |r| {
                    Ok(Membership {
                        slug: r.get(0)?,
                        relay: r.get(1)?,
                        joined: r.get(2)?,
                        channel: r.get(3)?,
                    })
                },
            )
            .map_err(|_| FAILED)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|_| FAILED)
    }

    fn admit(&self, i: &Invite) -> Result<bool> {
        let throttle = Ledger::open_scope(
            &self.home,
            &self.policy.seller,
            "auto",
            "admission",
            &self.creds.seller,
        )?;
        Ok(eligible(&throttle.db, &self.policy.seller, &i.slug)?
            && throttle.reserve(i, now())?.is_some())
    }

    async fn join(&self, i: Invite) -> Result<Membership> {
        let host = identity::host(&i.slug)?;
        let client = identity::client()?;
        let info = identity::read_response(
            client
                .get(format!("https://{host}/"))
                .header("Accept", "application/nostr+json")
                .send()
                .await
                .map_err(|_| FAILED)?,
        )
        .await?;
        let relay = PublicKey::from_hex(info["self"].as_str().ok_or(INVALID)?)
            .map_err(|_| INVALID)?
            .to_hex();
        let api = Hosted {
            client,
            host,
            community: &i.slug,
            grant: &self.creds.grant,
            proof: &self.proof,
            signer: &self.signer,
        };
        let ledger = Ledger::open_scope(
            &self.home,
            &self.policy.seller,
            &i.slug,
            &relay,
            &self.creds.seller,
        )?;
        let digest = ledger.reserve(&i, now())?.ok_or(FAILED)?;
        let consent = Consent {
            community: &i.slug,
            policy_version: &self.policy.policy_version,
            age_confirmed: self.policy.confirm_18_plus,
        };
        api.check_grant().await?;
        redeem_guarded(&api, consent, &i, || {
            pending(
                &ledger.db,
                &self.policy.seller,
                &i.slug,
                &relay,
                &self.policy.policy_version,
            )
        })
        .await?;
        let joined = now();
        let tx = ledger.db.unchecked_transaction().map_err(|_| FAILED)?;
        ledger.confirm(&digest)?;
        let n = tx.execute("UPDATE auto_memberships SET joined=?1 WHERE seller=?2 AND slug=?3 AND relay=?4 AND joined=0 AND disabled=0",
            params![joined,self.policy.seller,i.slug,relay]).map_err(|_|FAILED)?;
        if n != 1 {
            return Err(FAILED);
        }
        tx.commit().map_err(|_| FAILED)?;
        Ok(Membership {
            slug: i.slug,
            relay,
            joined,
            channel: None,
        })
    }

    async fn serve(&self, mut m: Membership) -> Result<()> {
        let p = &self.policy;
        let market = p.hook.starts_with("market:");
        // A legacy bare UUID only authorized the text hook. Store the stronger
        // approval with a mode prefix that legacy clients cannot parse as a UUID.
        let mut previous = m.channel.clone();
        m.channel = previous
            .as_deref()
            .and_then(|value| activated(value, market));
        let mut wait = 5;
        loop {
            if let Some(channel) = &m.channel {
                let mut listener = Seller::from_home(
                    self.home.clone(),
                    &p.hook,
                    channel.clone(),
                    p.handle.clone(),
                )?;
                listener.gate = Some(self.gate.clone());
                listener.approval = format!(
                    "auto:{}:{}:{}",
                    m.joined,
                    p.policy_version,
                    previous.as_deref().unwrap_or_default()
                );
                let started = std::time::Instant::now();
                let _ = runtime::run_signed(
                    &m.slug,
                    &m.relay,
                    &self.creds,
                    self.signer.clone(),
                    Some(listener),
                    &mut std::io::stderr(),
                )
                .await;
                if started.elapsed().as_secs() > 300 {
                    wait = 5;
                }
            } else if let Ok((channel, activation)) = runtime::activate(
                &m.slug,
                &m.relay,
                &self.creds,
                self.signer.clone(),
                &p.handle,
                m.joined,
                market,
            )
            .await
            {
                let channel = channel.to_string();
                let record = if market {
                    format!("market:{}:{channel}", activation.to_hex())
                } else {
                    channel.clone()
                };
                let n = database(&self.home)?.execute("UPDATE auto_memberships SET channel=?1 WHERE seller=?2 AND slug=?3 AND relay=?4 AND channel IS ?5 AND disabled=0",
                    params![record,p.seller,m.slug,m.relay,previous]).map_err(|_|FAILED)?;
                if n != 1 {
                    return Err(FAILED);
                }
                previous = Some(record);
                m.channel = Some(channel);
                eprintln!("seller buzz: {} admin activation confirmed", m.slug);
                wait = 5;
                continue;
            }
            tokio::time::sleep(Duration::from_secs(wait)).await;
            wait = (2 * wait).min(300);
        }
    }

    async fn run(
        &self,
        manual: BTreeSet<String>,
        mut inbox: mpsc::Receiver<Invite>,
        listed: Listed,
    ) -> Result<()> {
        let mut available = self.policy.max_communities.saturating_sub(manual.len());
        let mut workers = FuturesUnordered::new();
        let mut excluded = manual;
        excluded.extend(self.policy.blocked.iter().cloned());
        for m in self.saved_memberships()? {
            identity::host(&m.slug)?;
            if available > 0 && excluded.insert(m.slug.clone()) {
                available -= 1;
                if m.joined != 0 {
                    workers.push(self.serve(m));
                }
            }
        }
        let (tx, mut new_members) = mpsc::channel(1);
        {
            let intake = async {
                while available > 0 {
                    listed.set(true);
                    let Some(i) = inbox.recv().await else { break };
                    if excluded.contains(&i.slug) || i.expires <= now() {
                        continue;
                    }
                    listed.set(false);
                    // One serial admission lane, independent of established sockets.
                    match self.admit(&i) {
                        Ok(true) => (),
                        Ok(false) => continue,
                        Err(_) => {
                            eprintln!(
                                "seller buzz: admission unavailable; check membership storage"
                            );
                            continue;
                        }
                    }
                    let slug = i.slug.clone();
                    match self.join(i).await {
                        Ok(m) => {
                            eprintln!("seller buzz: {} joined; awaiting admin activation", m.slug);
                            excluded.insert(m.slug.clone());
                            available -= 1;
                            tx.send(m).await.map_err(|_| FAILED)?;
                        }
                        Err(_) => {
                            eprintln!(
                                "seller buzz: automatic join not confirmed; check status and membership"
                            );
                            // Count ambiguous claims against capacity. Fail closed on storage errors.
                            match database(&self.home)
                                .and_then(|db| eligible(&db, &self.policy.seller, &slug))
                            {
                                Ok(true) => (),
                                Ok(false) => {
                                    excluded.insert(slug);
                                    available -= 1;
                                }
                                Err(_) => break,
                            }
                        }
                    }
                }
                listed.set(false);
                Ok::<(), &'static str>(())
            };
            tokio::pin!(intake);
            // A single task owns every future; cancelling it drops all sockets.
            loop {
                tokio::select! {
                    Some(m) = new_members.recv() => workers.push(self.serve(m)),
                    result = &mut intake => {result?;break;}
                    Some(_) = workers.next(), if !workers.is_empty() => eprintln!("seller buzz: automatic listener stopped"),
                }
            }
        }
        inbox.close();
        while let Ok(m) = new_members.try_recv() {
            workers.push(self.serve(m));
        }
        while workers.next().await.is_some() {}
        Ok(())
    }
}

// Never rejoin after removal, policy changes, relay key rotation or a manual join.
fn eligible(db: &Connection, seller: &str, slug: &str) -> Result<bool> {
    db.query_row(
        "SELECT NOT EXISTS(SELECT 1 FROM auto_memberships WHERE seller=?1 AND slug=?2)
        AND NOT EXISTS(SELECT 1 FROM joins WHERE joined=1 AND instr(scope,?3)=1)",
        params![seller, slug, format!("{seller}:{slug}:")],
        |r| r.get(0),
    )
    .map_err(|_| FAILED)
}

pub(super) async fn run(
    home: PathBuf,
    signer: SignerHandle,
    gate: runtime::Gate,
    manual: BTreeSet<String>,
    rx: mpsc::Receiver<Invite>,
    listed: Listed,
) {
    let result = match State::load(home, signer, gate) {
        Ok(state) => state.run(manual, rx, listed.clone()).await,
        Err(e) => Err(e),
    };
    listed.set(false);
    if result.is_err() {
        eprintln!(
            "seller buzz: automatic onboarding disabled; check private policy, grant, hook and storage"
        );
    }
}

/// Local records only; a recorded activation is not proof of live connectivity.
pub fn status(home: &Path, out: &mut dyn Write) -> Result<()> {
    let key = crate::seller_node::signer::existing_public_key(home).map_err(|_| INVALID)?;
    if !home.join("buzz-joins.sqlite3").exists() {
        return Ok(());
    }
    let db = database(home)?;
    let mut stmt = db
        .prepare("SELECT slug,channel,disabled,joined FROM auto_memberships WHERE seller=?1 ORDER BY slug")
        .map_err(|_| FAILED)?;
    let mut rows = stmt.query([key.to_hex()]).map_err(|_| FAILED)?;
    while let Some(row) = rows.next().map_err(|_| FAILED)? {
        let slug: String = row.get(0).map_err(|_| FAILED)?;
        identity::host(&slug)?;
        let channel: Option<String> = row.get(1).map_err(|_| FAILED)?;
        let state = if row.get::<_, bool>(2).map_err(|_| FAILED)? {
            "disabled".to_owned()
        } else if row.get::<_, u64>(3).map_err(|_| FAILED)? == 0 {
            "claim-uncertain".to_owned()
        } else if let Some(id) = channel {
            format!(
                "activated mode={} stream={}",
                if id.starts_with("market:") {
                    "market"
                } else {
                    "hook"
                },
                activated(&id, id.starts_with("market:")).ok_or(INVALID)?
            )
        } else {
            "awaiting-admin".to_owned()
        };
        writeln!(out, "{slug} {state}").map_err(|_| FAILED)?;
    }
    Ok(())
}

pub async fn leave(home: &Path, seller: &str, slug: &str) -> Result<()> {
    use crate::seller_node::{LOCK_FILE, lock::HomeLock};
    identity::host(slug)?;
    let signer = crate::seller_node::signer::existing(home).map_err(|_| INVALID)?;
    if signer.public_key_hex() != seller {
        return Err(INVALID);
    }
    let _lock =
        HomeLock::acquire(home.join(LOCK_FILE)).map_err(|_| "stop the seller before leaving")?;
    for name in slots() {
        if home.join(&name).try_exists().map_err(|_| INVALID)?
            && read_approval(home, &name)?.community == slug
        {
            return Err("remove the manual approval first");
        }
    }
    let db = database(home)?;
    let relay: String = db
        .query_row(
            "UPDATE auto_memberships SET disabled=1 WHERE seller=?1 AND slug=?2 RETURNING relay",
            params![seller, slug],
            |r| r.get(0),
        )
        .map_err(|_| "expected an automatic membership")?;
    drop(db);
    const UNKNOWN: &str = "Disabled locally; remote leave not confirmed. Check Buzz membership.";
    let creds = saved(home).map_err(|_| UNKNOWN)?.credentials();
    runtime::leave(slug, &relay, &creds, signer)
        .await
        .map_err(|_| UNKNOWN)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn lost_claim_cannot_be_repeated_with_another_link() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let seller = crate::home::public_key_hex(&crate::home::bootstrap(path).unwrap()).unwrap();
        let ledger = Ledger::open_scope(path, &seller, "trial", "relay", &seller).unwrap();
        let db = database(path).unwrap();
        pending(&db, &seller, "trial", "relay", "policy").unwrap();
        drop(db);
        drop(ledger);
        let db = database(path).unwrap();
        assert!(!eligible(&db, &seller, "trial").unwrap());
        assert!(pending(&db, &seller, "trial", "other", "new").is_err());
        assert!(eligible(&db, &seller, "other").unwrap());
        let mut out = Vec::new();
        status(path, &mut out).unwrap();
        assert_eq!(out, b"trial claim-uncertain\n");
    }
    #[tokio::test]
    async fn leave_tombstone_survives_missing_grant_and_never_rejoins() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let home = crate::home::bootstrap(root).unwrap();
        let key = crate::home::public_key_hex(&home).unwrap();
        let ledger = Ledger::open_scope(root, &key, "trial", "relay", &key).unwrap();
        let db = database(root).unwrap();
        assert!(eligible(&db, &key, "trial").unwrap());
        db.execute("INSERT INTO auto_memberships(seller,slug,relay,joined,policy) VALUES (?1,'trial','relay',1,'version')",[&key]).unwrap();
        assert!(!eligible(&db, &key, "trial").unwrap());
        assert!(eligible(&db, &key, "trial2").unwrap());
        let check = || {
            let mut out = Vec::new();
            status(root, &mut out).unwrap();
            String::from_utf8(out).unwrap()
        };
        assert_eq!(check(), "trial awaiting-admin\n");
        let lock =
            crate::seller_node::lock::HomeLock::acquire(root.join(crate::seller_node::LOCK_FILE))
                .unwrap();
        assert!(leave(root, &key, "trial").await.is_err());
        drop(lock);
        assert_eq!(check(), "trial awaiting-admin\n");
        assert!(
            leave(root, &key, "trial")
                .await
                .unwrap_err()
                .contains("Disabled locally")
        );
        assert_eq!(check(), "trial disabled\n");
        assert!(!eligible(&ledger.db, &key, "trial").unwrap());
    }
}

#[test]
fn a_text_activation_is_not_marketplace_permission() {
    let id = Uuid::new_v4().to_string();
    let market = format!("market:{}:{id}", "ab".repeat(32));
    assert!(activated(&format!("market:{id}"), true).is_none());
    assert!(activated(&id, true).is_none());
    assert!(activated(&market, false).is_none());
    assert_eq!(activated(&id, false).as_ref(), Some(&id));
    assert_eq!(activated(&market, true).as_ref(), Some(&id));
}
