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
      policy TEXT NOT NULL, channel TEXT, PRIMARY KEY(seller,slug))",
    )
    .map_err(|_| FAILED)?;
    Ok(db)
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
          WHERE seller=?1 AND policy=?2 ORDER BY joined,slug",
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
        redeem(&api, consent, &i).await?;
        let joined = now();
        // A crash before commit leaves a used digest, never an auto-retry.
        ledger
            .db
            .execute_batch("BEGIN IMMEDIATE")
            .map_err(|_| FAILED)?;
        ledger.confirm(&digest)?;
        ledger.db.execute("INSERT INTO auto_memberships(seller,slug,relay,joined,policy) VALUES(?1,?2,?3,?4,?5)",
            params![self.policy.seller,i.slug,relay,joined,self.policy.policy_version]).map_err(|_|FAILED)?;
        ledger.db.execute_batch("COMMIT").map_err(|_| FAILED)?;
        Ok(Membership {
            slug: i.slug,
            relay,
            joined,
            channel: None,
        })
    }

    async fn serve(&self, mut m: Membership) -> Result<()> {
        let p = &self.policy;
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
            } else if let Ok(channel) = runtime::activate(
                &m.slug,
                &m.relay,
                &self.creds,
                self.signer.clone(),
                &p.handle,
                m.joined,
            )
            .await
            {
                let channel = channel.to_string();
                let n = database(&self.home)?.execute("UPDATE auto_memberships SET channel=?1 WHERE seller=?2 AND slug=?3 AND relay=?4 AND channel IS NULL",
                    params![channel,p.seller,m.slug,m.relay]).map_err(|_|FAILED)?;
                if n != 1 {
                    return Err(FAILED);
                }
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
                workers.push(self.serve(m));
            }
        }
        let (tx, mut new_members) = mpsc::channel(1);
        let intake = async {
            while available > 0 {
                listed.set(true);
                let Some(i) = inbox.recv().await else { break };
                if excluded.contains(&i.slug) || i.expires <= now() {
                    continue;
                }
                listed.set(false);
                // One serial admission lane, independent of established sockets.
                let throttle = Ledger::open_scope(
                    &self.home,
                    &self.policy.seller,
                    "auto",
                    "admission",
                    &self.creds.seller,
                )?;
                if !eligible(&throttle.db, &self.policy.seller, &i.slug)?
                    || throttle.reserve(&i, now())?.is_none()
                {
                    continue;
                }

                drop(throttle);
                match self.join(i).await {
                    Ok(m) => {
                        eprintln!("seller buzz: {} joined; awaiting admin activation", m.slug);
                        excluded.insert(m.slug.clone());
                        available -= 1;
                        tx.send(m).await.map_err(|_| FAILED)?;
                    }
                    Err(_) => eprintln!(
                        "seller buzz: automatic join not confirmed; check membership and terms before a fresh invite"
                    ),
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
