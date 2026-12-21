use super::*;

fn start(
    home: &crate::home::MaxplayerHome,
    signer: SignerHandle,
    client: nostr_sdk::Client,
) -> Option<Queue> {
    super::start(
        home,
        signer,
        client,
        #[cfg(target_os = "linux")]
        None,
    )
}
use crate::{home, private_content::transport, seller_node::signer};
use nostr_sdk::SecretKey;
use std::{cell::RefCell, fs, os::unix::fs::PermissionsExt};
use tempfile::tempdir;

fn setup(home: &Path, seller: PublicKey) -> Setup {
    Setup {
        home: home.to_owned(),
        community: "trial".into(),
        seller: seller.to_hex(),
        relay_key: Keys::generate().public_key().to_hex(),
        channel: Uuid::new_v4().to_string(),
        handle: "maxie".into(),
        hook: "test".into(),
        policy_version: "a".repeat(64),
        age_confirmed: true,
        unrestricted: false,
        thread_memory: true,
    }
}
fn local_seller(root: &Path) -> PublicKey {
    let h = home::bootstrap(root).unwrap();
    PublicKey::from_hex(&home::public_key_hex(&h).unwrap()).unwrap()
}

fn vault(owner: &Keys, seller: PublicKey) -> Vec<u8> {
    serde_json::to_vec(&json!({"seller":seller.to_hex(),"owner_signature":owner.sign_schnorr(&owner_message(seller,"kind=27235")).to_string(),
        "grant":{"issuer":"test","owner":owner.public_key().to_hex(),"token":"test"}})).unwrap()
}

#[test]
fn approval_needs_existing_seller_and_external_owner_signature() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let owner = Keys::generate();
    let other = Keys::generate().public_key();
    fs::write(
        root.join("config.toml"),
        "[agents.test]\nhook = ['/bin/false']\n",
    )
    .unwrap();
    assert!(setup(root, other).install(&vault(&owner, other)).is_err());
    assert!(!root.join("key").exists());
    let seller = local_seller(root);
    assert!(setup(root, other).install(&vault(&owner, other)).is_err());
    let mut bad: Value = serde_json::from_slice(&vault(&owner, seller)).unwrap();
    bad["owner_signature"] = json!(
        owner
            .sign_schnorr(&owner_message(other, "kind=27235"))
            .to_string()
    );
    assert!(
        setup(root, seller)
            .install(&serde_json::to_vec(&bad).unwrap())
            .is_err()
    );
    for field in ["agent", "owner"] {
        let mut old: Value = serde_json::from_slice(&vault(&owner, seller)).unwrap();
        old[field] = json!("legacy secret");
        assert!(
            setup(root, seller)
                .install(&serde_json::to_vec(&old).unwrap())
                .is_err()
        );
    }
    assert!(!root.join(FILE).exists());
    let a = install(root, seller);
    assert_eq!(a.credentials.seller, seller.to_hex());
    assert!(
        !fs::read_to_string(root.join(FILE))
            .unwrap()
            .contains(fs::read_to_string(root.join("key")).unwrap().trim())
    );
}
fn install(root: &Path, seller: PublicKey) -> Approval {
    fs::write(
        root.join("config.toml"),
        "[agents.test]\nhook = ['/bin/false']\n",
    )
    .unwrap();
    let owner = Keys::generate();
    let input = vault(&owner, seller);
    setup(root, seller).install(&input).unwrap();
    assert!(
        !fs::read_to_string(root.join(FILE))
            .unwrap()
            .contains(&owner.secret_key().to_secret_hex())
    );
    assert!(setup(root, seller).install(&input).is_err());
    read_approval(root, FILE).unwrap()
}
fn invite() -> Invite {
    Invite {
        slug: "trial".into(),
        code: format!("v2.{}", "A".repeat(43)),
        expires: now() + 900,
    }
}

#[test]
fn only_local_private_approval_can_select_a_community() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let seller = local_seller(dir.path());
    let mut a = install(root, seller);
    assert!(a.validate(root, seller).is_ok());
    assert!(a.validate(root, Keys::generate().public_key()).is_err());
    a.age_confirmed = false;
    assert!(a.validate(root, seller).is_err());
    a.age_confirmed = true;
    a.credentials.seller = Keys::generate().public_key().to_hex();
    assert!(a.validate(root, seller).is_err());
    fs::set_permissions(root.join(FILE), fs::Permissions::from_mode(0o644)).unwrap();
    assert!(read_approval(root, FILE).is_err());
}

#[test]
fn actual_web_sender_fixture() {
    // web/app/src/site/buzz-invite.ts sealInvite with disposable bytes [7;32].
    let keys = Keys::new(SecretKey::from_hex(&"07".repeat(32)).unwrap());
    let event: Event = serde_json::from_str(include_str!("web-fixture.json")).unwrap();
    let at = 1750000000;
    let i = decode(&keys, &event, at).unwrap();
    assert_eq!(i.slug, "trial");
    assert_eq!(i.code, invite().code);
    assert!(decode(&keys, &event, at + 900).is_none());
    assert!(decode(&keys, &event, at - 31).is_none());
    assert!(decode(&Keys::generate(), &event, at).is_none());
}

#[tokio::test]
async fn signer_only_releases_a_matching_buzz_invite_not_a_payment_or_chat() {
    let dir = tempdir().unwrap();
    let h = home::bootstrap(dir.path()).unwrap();
    let actor = signer::spawn(&h).unwrap();
    let client = crate::relay_transport::client(Keys::generate());
    assert!(start(&h, actor.clone(), client.clone()).is_none());
    install(
        dir.path(),
        PublicKey::from_hex(actor.public_key_hex()).unwrap(),
    );
    assert!(start(&h, actor.clone(), client).is_none());
    let seller = PublicKey::from_hex(actor.public_key_hex()).unwrap();
    let sender = Keys::generate();
    let link = format!(
        "https://trial.communities.buzz.xyz/invite/{}",
        invite().code
    );
    for (kind, target, url, valid) in [
        ("chat", seller, link.clone(), false),
        (
            "maxplayer.buzz.invite.v1",
            sender.public_key(),
            link.clone(),
            false,
        ),
        (
            "maxplayer.buzz.invite.v1",
            seller,
            link.replace("trial", "evil@trial"),
            false,
        ),
        (
            "maxplayer.buzz.invite.v1",
            seller,
            format!("{link}?x"),
            false,
        ),
        ("maxplayer.buzz.invite.v1", seller, link, true),
    ] {
        let mut received = false;
        for _ in 0..3 {
            let t = now();
            let msg = json!({"type":kind,"seller":target.to_hex(),"link":url,"expires":t+900});
            let event = transport::wrap(&sender, seller, msg.to_string())
                .await
                .unwrap();
            if now() != t {
                continue;
            }
            assert!(
                actor
                    .unwrap_payment_wrap(event.clone())
                    .await
                    .unwrap()
                    .unwrap()
                    .is_none()
            );
            assert_eq!(actor.buzz_invite(event).await.unwrap().is_some(), valid);
            received = true;
            break;
        }
        assert!(received);
    }
}

struct Mock {
    version: String,
    status: String,
    role: String,
    host: String,
    calls: RefCell<Vec<String>>,
}
impl Mock {
    fn new() -> Self {
        Self {
            version: "a".repeat(64),
            status: "joined".into(),
            role: "member".into(),
            host: "trial.communities.buzz.xyz".into(),
            calls: RefCell::default(),
        }
    }
}
impl Api for Mock {
    async fn check_grant(&self) -> Result<()> {
        self.calls.borrow_mut().push("grant".into());
        Ok(())
    }
    async fn request(&self, step: Step, body: Option<Value>) -> Result<Value> {
        self.calls.borrow_mut().push(step.path().into());
        Ok(match step {
            Step::Policy => {
                assert!(body.is_none());
                json!({"policy":{"version":self.version}})
            }
            Step::Accept => {
                assert_eq!(
                    body.unwrap(),
                    json!({"code":invite().code,"policy_version":self.version,"age_confirmed":true})
                );
                json!({"receipt":"synthetic"})
            }
            Step::Claim => {
                assert_eq!(
                    body.unwrap(),
                    json!({"code":invite().code,"policy_receipt":"synthetic"})
                );
                json!({"status":self.status,"host":self.host,"role":self.role})
            }
        })
    }
}
#[tokio::test]
async fn policy_before_consent_and_membership_binding() {
    let dir = tempdir().unwrap();
    let a = install(dir.path(), local_seller(dir.path()));
    let mut api = Mock::new();
    let mut i = invite();
    i.slug = "other".into();
    assert!(redeem(&api, a.consent(), &i).await.is_err());
    i = invite();
    i.expires = now();
    assert!(redeem(&api, a.consent(), &i).await.is_err());
    assert!(api.calls.borrow().is_empty());
    api.version = "b".repeat(64);
    assert!(redeem(&api, a.consent(), &invite()).await.is_err());
    assert_eq!(*api.calls.borrow(), ["join-policy"]);
    api = Mock::new();
    redeem(&api, a.consent(), &invite()).await.unwrap();
    assert_eq!(
        *api.calls.borrow(),
        ["join-policy", "invites/accept-policy", "invites/claim"]
    );
    api.status = "already_member".into();
    redeem(&api, a.consent(), &invite()).await.unwrap();
    api.role = "admin".into();
    assert!(redeem(&api, a.consent(), &invite()).await.is_err());
    api.role = "member".into();
    api.host = "other.communities.buzz.xyz".into();
    assert!(redeem(&api, a.consent(), &invite()).await.is_err());
    api.host = "trial.communities.buzz.xyz".into();
    api.status = "pending".into();
    assert!(redeem(&api, a.consent(), &invite()).await.is_err());
}

#[test]
fn restart_never_redeems_a_used_code_or_rejoins_after_success() {
    let dir = tempdir().unwrap();
    let seller = local_seller(dir.path());
    let a = install(dir.path(), seller);
    a.validate(dir.path(), seller).unwrap();
    let open = || Ledger::open(dir.path(), &a).unwrap();
    let t = now();
    let mut i = invite();
    open().reserve(&i, t).unwrap().unwrap();
    assert!(open().reserve(&i, t + 61).unwrap().is_none());
    i.code = format!("v2.{}", "B".repeat(43));
    assert!(open().reserve(&i, t + 1).unwrap().is_none());
    let digest = open().reserve(&i, t + 61).unwrap().unwrap();
    open().confirm(&digest).unwrap();
    assert!(open().joined().unwrap());
    i.code = format!("v2.{}", "C".repeat(43));
    assert!(open().reserve(&i, t + 122).unwrap().is_none());
}

#[tokio::test]
async fn signer_to_claim_ignores_noise_and_never_reclaims_on_redelivery() {
    let dir = tempdir().unwrap();
    let h = home::bootstrap(dir.path()).unwrap();
    let actor = signer::spawn(&h).unwrap();
    let seller = PublicKey::from_hex(actor.public_key_hex()).unwrap();
    let a = install(dir.path(), seller);
    a.validate(dir.path(), seller).unwrap();
    let sender = Keys::generate();
    let api = Mock::new();
    let ledger = Ledger::open(dir.path(), &a).unwrap();
    let (tx, mut rx) = mpsc::channel(8);
    tx.send(
        transport::wrap(&sender, seller, "not an invite".into())
            .await
            .unwrap(),
    )
    .await
    .unwrap();
    for slug in ["other", "trial"] {
        let wrap = loop {
            let t = now();
            let body = json!({"type":"maxplayer.buzz.invite.v1","seller":seller.to_hex(),
                "link":format!("https://{slug}.communities.buzz.xyz/invite/{}",invite().code),"expires":t+900});
            let event = transport::wrap(&sender, seller, body.to_string())
                .await
                .unwrap();
            if t == now() {
                break event;
            }
        };
        tx.send(wrap.clone()).await.unwrap();
        tx.send(wrap).await.unwrap();
    }
    drop(tx);
    let (trial, mut inbox) = mpsc::channel(4);
    let (other, mut other_inbox) = mpsc::channel(4);
    dispatch(
        &actor,
        &mut rx,
        [("trial".into(), trial), ("other".into(), other)].into(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(other_inbox.len(), 2);
    assert_eq!(other_inbox.recv().await.unwrap().slug, "other");
    assert_eq!(inbox.len(), 2);
    await_membership(&api, &a, &ledger, &mut inbox)
        .await
        .unwrap();
    assert!(ledger.joined().unwrap());
    await_membership(&api, &a, &ledger, &mut inbox)
        .await
        .unwrap();
    assert_eq!(
        *api.calls.borrow(),
        [
            "grant",
            "join-policy",
            "invites/accept-policy",
            "invites/claim"
        ]
    );
}

#[test]
fn web_forwarder_fixture_does_not_refresh_the_original_invite() {
    let keys = Keys::new(SecretKey::from_hex(&"07".repeat(32)).unwrap());
    let event: Event = serde_json::from_str(include_str!("forward-fixture.json")).unwrap();
    let at = 1750000000;
    assert!(event.content.len() <= 16384);
    let i = decode(&keys, &event, at + 100).unwrap();
    assert_eq!(i.slug, "trial");
    assert_eq!(i.code, invite().code);
    assert_eq!(i.expires, at + 900);
    assert!(decode(&keys, &event, at + 900).is_none());
    assert!(decode(&Keys::generate(), &event, at + 100).is_none());
}

#[tokio::test]
async fn shutdown_joins_a_listener_even_after_it_drops_the_invitation_queue() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (tx, rx) = mpsc::channel(1);
            let (started, ready) = tokio::sync::oneshot::channel();
            let (still_running, done) = tokio::sync::oneshot::channel::<()>();
            let task = tokio::task::spawn_local(async move {
                drop(rx);
                started.send(()).unwrap();
                std::future::pending::<()>().await;
                drop(still_running);
            });
            let queue = Queue {
                announced: Default::default(),
                listed: Default::default(),
                tx,
                task: std::cell::RefCell::new(Some(task)),
            };
            ready.await.unwrap();
            assert!(queue.tx.is_closed());
            queue.stop().await;
            queue.stop().await;
            assert!(done.await.is_err());
        })
        .await;
}

#[tokio::test]
async fn enrollment_preflight_and_no_overwrite_before_dispatch() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let seller = local_seller(root);
    let owner = Keys::generate();
    let public = owner.public_key().to_hex();
    let path = root.join("buzz-enrollment.json");
    let input = |key: PublicKey| {
        serde_json::to_vec(&json!({
            "owner":public, "seller":seller.to_hex(), "session_token":"test",
            "owner_signature":owner.sign_schnorr(&owner_message(key,"kind=27235")).to_string()
        }))
        .unwrap()
    };
    assert!(
        enroll(
            root,
            &seller.to_hex(),
            &public,
            &input(owner.public_key()),
            false
        )
        .await
        .is_err()
    );
    assert!(!path.exists());
    fs::write(&path, "existing").unwrap();
    assert_eq!(
        enroll(root, &seller.to_hex(), &public, &input(seller), false).await,
        Err("cannot create buzz-enrollment.json; never overwrites")
    );
    assert_eq!(fs::read_to_string(path).unwrap(), "existing");
}

#[test]
fn desktop_approval_requires_explicit_consent_and_preserves_tag() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let seller = local_seller(root);
    fs::write(
        root.join("config.toml"),
        "[agents.test]\nhook = ['/bin/false']\n",
    )
    .unwrap();
    let owner = Keys::generate();
    let public = owner.public_key().to_hex();
    let tag = json!([
        "auth",
        public,
        "",
        owner.sign_schnorr(&owner_message(seller, "")).to_string()
    ]);
    let mut v: Value = serde_json::from_slice(&vault(&owner, seller)).unwrap();
    v["owner_signature"] = tag.clone();
    let data = serde_json::to_vec(&v).unwrap();
    assert!(setup(root, seller).install(&data).is_err());
    let mut setup = setup(root, seller);
    setup.unrestricted = true;
    setup.install(&data).unwrap();
    let mut saved = read_approval(root, FILE).unwrap();
    assert!(saved.validate(root, seller).is_ok());
    assert_eq!(saved.owner_signature.tag(&public), tag);
    saved.unrestricted = false;
    assert!(saved.validate(root, seller).is_err());
}

#[test]
fn full_hosted_policy_fits_but_other_join_responses_stay_small() {
    let mut document = Vec::new();
    for chunk in vec![b'p'; 111_636].chunks(8192) {
        Step::Policy.append_response(&mut document, chunk).unwrap();
    }
    assert_eq!(document.len(), 111_636);
    document.resize(256 * 1024, 0);
    assert!(Step::Policy.append_response(&mut document, &[0]).is_err());
    assert_eq!(document.len(), 256 * 1024);
    for step in [Step::Accept, Step::Claim] {
        let mut bytes = Vec::new();
        step.append_response(&mut bytes, &vec![0; 64 * 1024])
            .unwrap();
        assert!(step.append_response(&mut bytes, &[1]).is_err());
        assert_eq!(bytes.len(), 64 * 1024);
    }
}

#[tokio::test]
async fn direct_claim_uses_private_saved_vault_and_daemon_ledger() {
    let dir = tempdir().unwrap();
    let home = dir.path();
    let seller = local_seller(home);
    let owner = Keys::generate();
    let file = home.join(ENROLLMENT);
    fs::write(&file, vault(&owner, seller)).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(saved(home).is_err());
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(setup(home, seller).install_saved().is_err());
    assert!(!home.join(FILE).exists());
    fs::write(
        home.join("config.toml"),
        "[agents.test]\nhook = ['/bin/false']\n",
    )
    .unwrap();
    setup(home, seller).install_saved().unwrap();
    let a = read_approval(home, FILE).unwrap();
    let ledger = Ledger::open(home, &a).unwrap();
    let digest = ledger.reserve(&invite(), now()).unwrap().unwrap();
    ledger.confirm(&digest).unwrap();
    let link = format!(
        "https://trial.communities.buzz.xyz/invite/v2.{}",
        "a".repeat(43)
    );
    let mut join = DirectJoin {
        home,
        seller: &a.seller,
        community: &a.community,
        relay_key: &a.relay_key,
        policy_version: &a.policy_version,
        age_confirmed: true,
        unrestricted: false,
    };
    assert_eq!(
        join.claim(link.as_bytes()).await.unwrap(),
        JoinOutcome::PreviouslyRecorded
    );
    assert!(
        join.claim(link.replace("trial", "other").as_bytes())
            .await
            .is_err()
    );
    assert!(join.claim(format!("{link}?foo").as_bytes()).await.is_err());
    join.unrestricted = true;
    assert!(join.claim(link.as_bytes()).await.is_err());
    join.unrestricted = false;
    join.age_confirmed = false;
    assert!(join.claim(link.as_bytes()).await.is_err());
}

#[test]
fn multiple_approvals_survive_restart_and_removal_independently() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let seller = local_seller(root);
    let first = install(root, seller);
    let input = vault(&Keys::generate(), seller);
    let add = || {
        let mut b = setup(root, seller);
        b.community = "second".into();
        b.install(&input)
    };
    add().unwrap();
    let second = read_approval(root, "buzz-approval-2.json").unwrap();
    assert_eq!(second.community, "second");
    second.validate(root, seller).unwrap();
    let ledger = Ledger::open(root, &first).unwrap();
    let digest = ledger.reserve(&invite(), now()).unwrap().unwrap();
    ledger.confirm(&digest).unwrap();
    assert!(!Ledger::open(root, &second).unwrap().joined().unwrap());
    assert!(Ledger::open(root, &first).unwrap().joined().unwrap());
    fs::remove_file(root.join(FILE)).unwrap();
    assert!(add().is_err());
    assert!(!root.join(FILE).exists());
    assert_eq!(
        read_approval(root, "buzz-approval-2.json").unwrap().channel,
        second.channel
    );
}

#[tokio::test]
async fn public_discovery_needs_explicit_private_consent_and_retracts_at_capacity() {
    use std::os::unix::fs::OpenOptionsExt;
    let dir = tempdir().unwrap();
    let root = dir.path();
    let mut home = home::bootstrap(root).unwrap();
    home.config.review.buzz_messages = true;
    let actor = signer::spawn(&home).unwrap();
    let seller = PublicKey::from_hex(actor.public_key_hex()).unwrap();
    let client = crate::relay_transport::client(Keys::generate());
    assert!(start(&home, actor.clone(), client.clone()).is_none());
    fs::write(
        root.join("config.toml"),
        "[agents.test]\nhook = ['/bin/false']\n",
    )
    .unwrap();
    let write = |name: &str, data: &[u8]| {
        OpenOptions::new()
            .mode(0o600)
            .create(true)
            .write(true)
            .truncate(true)
            .open(root.join(name))
            .unwrap()
            .write_all(data)
            .unwrap();
    };
    write(ENROLLMENT, &vault(&Keys::generate(), seller));
    let mut p = json!({"seller":seller.to_hex(),"confirm_18_plus":true,"accept_hosted_invites":true,
       "advertise":true,"max_communities":1,"handle":"expert","hook":"test","policy_version":"a".repeat(64),
       "blocked":["blocked"],"allow_unrestricted_owner":false});
    let check = |p: Value, want| {
        let client = client.clone();
        let actor = actor.clone();
        let h = &home;
        write(auto::FILE, p.to_string().as_bytes());
        async move {
            let queue = start(h, actor, client).unwrap();
            tokio::task::yield_now().await;
            assert_eq!(queue.accepting_invites(), want);
            assert_eq!(queue.listing_changed(), want);
            queue.mark_announced(want);
            assert!(!queue.listing_changed());
            queue.stop().await;
            assert!(!queue.accepting_invites());
            assert_eq!(queue.listing_changed(), want);
        }
    };
    tokio::task::LocalSet::new()
        .run_until(async {
            for field in ["advertise", "confirm_18_plus", "accept_hosted_invites"] {
                p[field] = json!(false);
                check(p.clone(), false).await;
                p[field] = json!(true);
            }
            check(p.clone(), true).await;
            install(root, seller);
            check(p.clone(), false).await;
        })
        .await;
}

#[tokio::test]
async fn claim_guard_runs_after_policy_and_before_irreversible_claim() {
    let dir = tempdir().unwrap();
    let a = install(dir.path(), local_seller(dir.path()));
    let mut api = Mock::new();
    assert!(
        redeem_guarded(&api, a.consent(), &invite(), || Err(FAILED))
            .await
            .is_err()
    );
    assert_eq!(
        *api.calls.borrow(),
        ["join-policy", "invites/accept-policy"]
    );
    api.version = "b".repeat(64);
    assert!(
        redeem_guarded(&api, a.consent(), &invite(), || panic!(
            "policy mismatch must not reserve"
        ))
        .await
        .is_err()
    );
}

#[cfg(target_os = "linux")]
#[test]
fn pilot_preserves_approval_and_never_falls_back_on_revocation() {
    let dir = tempdir().unwrap();
    let home = dir.path();
    let seller = local_seller(home);
    let a = install(home, seller);
    let approval = private_file(home, FILE).unwrap();
    let select = || {
        a.validate(home, seller)?;
        pilot_listener(home, FILE, &approval, &a)
    };
    assert!(select().unwrap().is_none());
    let grant = home.join("buzz-runtime.json");
    let marker = home.join("buzz-pilot-trial.json");
    let write = |path: &Path, value: &Value| {
        fs::write(path, value.to_string()).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    };
    let owner = &a.credentials.grant.owner;
    let mut data = json!({"community":a.community,"seller":a.seller,"channel":a.channel,
        "buyer":owner,"admin":owner,"relay_key":a.relay_key,"policy_version":a.policy_version,
        "trial":"ca".repeat(16),"issued":now(),"expires":now()+300,
        "allow_free_sandbox_and_screening":true,
        "opencode_file_credential":{"path":"/lab/test.json","field":"api_key","env":"LAB_KEY",
        "upstream":"https://provider.example","endpoint_args":["--endpoint"]}});
    let pin = |v: &Value| {
        write(&grant, v);
        write(
            &marker,
            &json!({"allow_owner_pilot":true,
            "approval_sha256":hex::encode(Sha256::digest(&approval)),
            "grant_sha256":hex::encode(Sha256::digest(v.to_string().as_bytes()))}),
        );
    };
    pin(&data);
    assert!(select().is_err());
    let ledger = Ledger::open(home, &a).unwrap();
    let digest = ledger.reserve(&invite(), now()).unwrap().unwrap();
    ledger.confirm(&digest).unwrap();
    let active = select().unwrap().unwrap();
    active.check_pilot().unwrap();
    fs::remove_file(&grant).unwrap();
    assert!(active.check_pilot().is_err());
    assert!(select().is_err());
    let mut other = data.clone();
    other["buyer"] = json!(Keys::generate().public_key().to_hex());
    pin(&other);
    assert!(select().is_err());
    pin(&data);
    data["trial"] = json!("de".repeat(16));
    write(&grant, &data);
    assert!(select().is_err());
    pin(&data);
    assert!(active.check_pilot().is_err());
    drop(active);
    let restarted = select().unwrap().unwrap();
    fs::remove_file(&marker).unwrap();
    assert!(restarted.check_pilot().is_err());
    drop(restarted);
    std::os::unix::fs::symlink("missing", &marker).unwrap();
    assert!(select().is_err());
    fs::remove_file(&marker).unwrap();
    fs::remove_file(&grant).unwrap();
    assert!(select().unwrap().is_none());
    assert_eq!(private_file(home, FILE).unwrap(), approval);
}
