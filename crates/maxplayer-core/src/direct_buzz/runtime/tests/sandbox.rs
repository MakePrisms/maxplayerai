use super::*;
use crate::seller_node::{
    run::connector_slots::{Lease, Slots},
    shutdown::DrainSignal,
};
use std::{
    cell::{Cell, RefCell},
    os::unix::fs::PermissionsExt,
    path::Path,
    rc::Rc,
};

struct Output(Rc<RefCell<Vec<u8>>>);
impl Write for Output {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Case {
    Pass,
    Missing,
    Revoked,
    Refused,
    BlockOutput,
    BlockInput,
}
struct Fixture {
    case: Case,
    slots: Slots,
    calls: Cell<u32>,
    reviews: Cell<u32>,
    path: RefCell<PathBuf>,
}
impl Screening for Fixture {
    fn backend(&self) -> Option<&dyn trial::Backend> {
        Some(self)
    }
    fn capacity(&self) -> Arc<tokio::sync::Semaphore> {
        Arc::new(tokio::sync::Semaphore::new(1))
    }
    async fn allow(&self, signer: &SignerHandle, event: Event) -> bool {
        event.verify().unwrap();
        self.reviews.set(self.reviews.get() + 1);
        let output = event.pubkey.to_hex() == signer.public_key_hex();
        if output {
            self.case != Case::BlockOutput
        } else {
            self.case != Case::BlockInput
        }
    }
}
#[async_trait::async_trait(?Send)]
impl trial::Backend for Fixture {
    fn sessions(&self) -> crate::home::SessionsConfig {
        Default::default()
    }
    fn admits(&self, grant: &trial::Grant) -> bool {
        grant.test_provider()
            == (self.case == Case::Pass)
                .then(trial::example_provider)
                .as_ref()
    }
    fn acquire(&self, grant: &trial::Grant) -> Option<Lease> {
        assert!(self.admits(grant));
        self.slots.enter(&DrainSignal::new())
    }
    async fn run(&self, grant: &trial::Grant, dir: &Path, task: &str) -> Option<String> {
        assert!(self.admits(grant));
        assert_eq!(self.slots.running(), 1);
        self.calls.set(self.calls.get() + 1);
        *self.path.borrow_mut() = dir.to_owned();
        if self.case == Case::Revoked {
            return std::future::pending().await;
        }
        let f = dir.join("example");
        let task = if let Some((history, current)) = task.split_once("\nCurrent user request: ") {
            assert!(history.contains(r#"["one","saved"]"#));
            if self.calls.get() >= 3 {
                assert!(history.contains(r#"["two","updated"]"#));
            }
            current
        } else {
            task
        };
        match task {
            "one" => {
                std::fs::write(&f, "a").unwrap();
                Some("saved".into())
            }
            "two" => {
                assert_eq!(std::fs::read(&f).unwrap(), b"a");
                std::fs::write(&f, "ab").unwrap();
                Some("updated".into())
            }
            "three" => std::fs::read_to_string(f).ok(),
            _ => panic!("unexpected fixture request: {task:?}"),
        }
    }
}

async fn snapshot(
    ws: &mut Socket,
    relay: &Keys,
    agent: &str,
    buyer: &str,
    admin: &str,
    allow: bool,
) {
    let r = receive(ws).await.unwrap();
    let c = receive(ws).await.unwrap();
    assert_eq!(r[2]["kinds"], json!([13534]));
    let mut rows = vec![vec!["member", agent], vec!["member", admin, "admin"]];
    if buyer != admin {
        rows.push(vec!["member", buyer]);
    }
    let member = signed(
        relay,
        13534,
        "",
        &rows.iter().map(Vec::as_slice).collect::<Vec<_>>(),
    );
    let room = signed(
        relay,
        39002,
        "",
        &[
            &["d", ROOM],
            &["t", "stream"],
            &["p", agent],
            &["p", admin],
            &["p", if allow { buyer } else { "absent" }],
        ],
    );
    for (req, event) in [(r, member), (c, room)] {
        send(ws, json!(["EVENT", req[1], event])).await.unwrap();
        send(ws, json!(["EOSE", req[1]])).await.unwrap();
    }
    for _ in 0..2 {
        assert_eq!(receive(ws).await.unwrap()[0], "CLOSE");
    }
}

async fn scenario(case: Case, owner_pilot: bool) {
    conversation(case, owner_pilot, false).await
}

async fn conversation(case: Case, owner_pilot: bool, continuous: bool) {
    let (a, mut b) = pair().await;
    let (signer, key) = local_signer();
    let relay = Keys::generate();
    let user = Keys::generate();
    let owner = if owner_pilot {
        user.clone()
    } else {
        Keys::generate()
    };
    let (agent, buyer, admin, authority) = (
        key.to_hex(),
        user.public_key().to_hex(),
        owner.public_key().to_hex(),
        relay.public_key().to_hex(),
    );
    let mut s = Session {
        ws: a,
        signer,
        authority: relay.public_key(),
        since: now(),
        stream: Some(Stream::new(key, ROOM.parse().unwrap(), "expert").unwrap()),
        pending: VecDeque::new(),
        serial: 0,
    };
    let home = tempfile::tempdir().unwrap();
    let grant = home.path().join(if continuous {
        "buzz-sandbox-example.json"
    } else {
        "buzz-runtime.json"
    });
    let mut data = json!({"community":"example","seller":agent,"channel":ROOM,"buyer":buyer,"admin":admin,"relay_key":authority,"policy_version":"ab".repeat(32),"trial":"ca".repeat(16),"issued":now(),"expires":now()+300,"allow_free_sandbox_and_screening":true});
    if case == Case::Pass {
        data["opencode_file_credential"] = json!(trial::example_provider());
    }
    if continuous {
        data["buyer"] = json!(admin);
        data["members"] = json!(!owner_pilot);
        data["continuous"] = json!(true);
        data["issued"] = json!(now() - 7200);
        data["expires"] = json!(0);
    }
    std::fs::write(&grant, data.to_string()).unwrap();
    std::fs::set_permissions(&grant, std::fs::Permissions::from_mode(0o600)).unwrap();
    let slot = "buzz-approval.json";
    let approval = b"fixture";
    if owner_pilot || continuous {
        use sha2::{Digest, Sha256};
        // The join tests cover validation of the saved approval. Exercise
        // the pinned lease and both signatures through a real local socket.

        let marker = json!({
            "allow_owner_pilot":true, "thread_consent":continuous, "scoped":continuous,
            "approval_sha256":hex::encode(Sha256::digest(approval)),
            "grant_sha256":hex::encode(Sha256::digest(data.to_string().as_bytes())),
        });
        for (name, bytes) in [
            (slot, approval.as_slice()),
            ("buzz-pilot-example.json", marker.to_string().as_bytes()),
        ] {
            let path = home.path().join(name);
            std::fs::write(&path, bytes).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
    }
    let seller = Seller::sandbox(
        home.path(),
        &agent,
        "example",
        &authority,
        &"ab".repeat(32),
        ROOM,
        "expert",
    )
    .unwrap();
    assert!(
        Seller::sandbox(
            home.path(),
            &agent,
            "other",
            &authority,
            &"ab".repeat(32),
            ROOM,
            "expert"
        )
        .is_err()
    );
    let seller = if owner_pilot || continuous {
        let pinned = seller.pin_pilot(slot, approval, &admin).unwrap();
        assert!(trial::hook_lease(home.path(), "example").is_err());
        pinned
    } else {
        assert_ne!(buyer, admin);
        seller
    };
    let gate = Fixture {
        case,
        slots: Slots::single(),
        calls: Cell::new(0),
        reviews: Cell::new(0),
        path: RefCell::default(),
    };
    let mut out = Output(Rc::default());
    let console = out.0.clone();
    let server = async {
        roster(&mut b, &relay, &agent, true).await;
        assert_eq!(receive(&mut b).await.unwrap()[1], "mentions");
        send(&mut b, json!(["EOSE", "mentions"])).await.unwrap();
        macro_rules! check {
            ($allow:expr) => {
                snapshot(&mut b, &relay, &agent, &buyer, &admin, $allow).await
            };
        }
        check!(true);
        let challenge = if continuous {
            String::new()
        } else {
            loop {
                let log = String::from_utf8(console.borrow().clone()).unwrap();
                if let Some((_, value)) = log.split_once("not active): ") {
                    break value.trim().to_owned();
                }
                tokio::task::yield_now().await;
            }
        };
        let desktop = |who: &Keys, text: &str, tags: Vec<&[&str]>| {
            if owner_pilot {
                let id = Uuid::new_v4().to_string();
                let client = ["client-id", &id];
                let ms = ["ms", "137"];
                let mut all = tags.clone();
                all.extend([client.as_slice(), ms.as_slice()]);
                signed(who, 9, &format!("@expert {text}"), &all)
            } else {
                signed(who, 9, &format!("@expert {text}"), &tags)
            }
        };
        let msg = |who: &Keys, text: &str| desktop(who, text, vec![&["h", ROOM], &["p", &agent]]);
        macro_rules! post {
            ($event:expr) => {
                send(&mut b, json!(["EVENT", "mentions", $event]))
                    .await
                    .unwrap()
            };
        }
        let first = if continuous {
            let first = msg(&user, "one");
            post!(first.clone());
            check!(true);
            check!(true);
            let notice: Event =
                serde_json::from_value(receive(&mut b).await.unwrap()[1].clone()).unwrap();
            notice.verify().unwrap();
            let phrase = notice
                .content
                .strip_prefix("To start, type ")
                .unwrap()
                .split_once(" in this thread")
                .unwrap()
                .0;
            assert_eq!(phrase.strip_prefix("confirm ").unwrap().len(), 10);
            assert!(!notice.content.contains("turn(s)"));
            send(&mut b, json!(["OK", notice.id, true, ""]))
                .await
                .unwrap();
            let root = first.id.to_hex();
            let sub = receive(&mut b).await.unwrap();
            assert_eq!(sub[1], "threads");
            assert_eq!(sub[2]["#e"], json!([root]));
            assert_eq!(sub[2]["#h"], json!([ROOM]));
            assert_eq!(sub[2]["authors"], json!([buyer]));
            assert_eq!(sub[2]["limit"], 0);
            send(&mut b, json!(["EOSE", "threads"])).await.unwrap();
            let parent = notice.id.to_hex();
            let root_tag = ["e", root.as_str(), "", "root"];
            let parent_tag = ["e", parent.as_str(), "", "reply"];
            let target = ["p", agent.as_str()];
            let tags: Vec<&[&str]> = vec![&["h", ROOM], &root_tag, &parent_tag, &target];
            post!(desktop(&Keys::generate(), "confirm", tags.clone()));
            let flat = ["e", root.as_str(), "", "reply"];
            let flat_tags: &[&[&str]] = &[&["h", ROOM], &flat];
            for bad in [
                signed(&user, 9, "confirm", flat_tags),
                signed(&user, 9, "confirm not-a-code", flat_tags),
                signed(&Keys::generate(), 9, phrase, flat_tags),
            ] {
                send(&mut b, json!(["EVENT", "threads", bad]))
                    .await
                    .unwrap();
            }
            let consent = if owner_pilot {
                signed(&user, 9, "confirm", &tags[..3])
            } else {
                signed(&user, 9, phrase, flat_tags)
            };
            send(&mut b, json!(["EVENT", "threads", consent]))
                .await
                .unwrap();
            check!(true);
            first
        } else {
            post!(msg(&user, &format!("job {challenge} before")));
            post!(msg(
                &owner,
                &format!("enable free sandbox screening {challenge}")
            ));
            check!(true);
            post!(msg(&user, "consent free sandbox screening old-connection"));
            post!(msg(&user, &format!("job {challenge} not-authorized")));
            post!(msg(
                &user,
                &format!("consent free sandbox screening {challenge}")
            ));
            check!(true);
            post!(msg(&Keys::generate(), &format!("job {challenge} impostor")));
            post!(msg(&user, "job old-connection replay"));
            msg(&user, &format!("job {challenge} one"))
        };
        let mut event = first.clone();
        for (i, answer) in ["saved", "updated", "ab", "ab"]
            .into_iter()
            .take(if continuous { 4 } else { 3 })
            .enumerate()
        {
            if continuous && (i == 1 || i == 3) {
                let root = first.id.to_hex();
                let flat = ["e", root.as_str(), "", "reply"];
                let h = ["h", ROOM];
                let unrelated = Keys::generate().public_key().to_hex();
                let other = ["p", unrelated.as_str()];
                let addressed = signed(&user, 9, "foreign", &[&h, &flat, &other]);
                assert!(has(&addressed, "p", &unrelated));
                let wrong = ["e", &"cd".repeat(32), "", "reply"];
                for bad in [
                    signed(&Keys::generate(), 9, "foreign", &[&h, &flat]),
                    signed(&user, 9, "foreign", &[&h, &wrong]),
                    addressed,
                    signed(&user, 9, "@someone-else foreign", &[&h, &flat]),
                    signed(&user, 9, "unrelated", &[&h]),
                ] {
                    send(&mut b, json!(["EVENT", "threads", bad]))
                        .await
                        .unwrap();
                }
                let text = if i == 1 { "two" } else { "three" };
                let client = Uuid::new_v4().to_string();
                let flat_event = signed(
                    &user,
                    9,
                    text,
                    &[&h, &flat, &["client-id", &client], &["ms", "42"]],
                );
                for _ in 0..2 {
                    send(&mut b, json!(["EVENT", "threads", flat_event]))
                        .await
                        .unwrap();
                }
            } else if i > 0 || !continuous {
                post!(event.clone());
                post!(event.clone());
            }
            check!(true);
            if case == Case::BlockInput {
                break;
            }
            check!(true);
            if case == Case::Revoked {
                while gate.calls.get() == 0 {
                    tokio::task::yield_now().await;
                }
                std::fs::remove_file(&grant).unwrap();
                break;
            }
            if case == Case::BlockOutput {
                break;
            }
            check!(case != Case::Missing);
            if case == Case::Missing {
                break;
            }
            let sent = receive(&mut b).await.unwrap();
            assert_eq!(sent[0], "EVENT");
            let reply: Event = serde_json::from_value(sent[1].clone()).unwrap();
            reply.verify().unwrap();
            assert_eq!(reply.pubkey, key);
            assert_eq!(reply.content, answer);
            let refs: Vec<_> = reply
                .tags
                .iter()
                .map(|t| t.as_slice())
                .filter(|t| t[0] == "e")
                .collect();
            assert_eq!(refs.len(), 1);
            assert_eq!(refs[0], ["e", &first.id.to_hex(), "", "reply"]);
            send(&mut b, json!(["OK", reply.id, case != Case::Refused, ""]))
                .await
                .unwrap();
            if case == Case::Refused {
                break;
            }
            let task = if i == 0 { "two" } else { "three" };
            let root = first.id.to_hex();
            let parent = reply.id.to_hex();
            let root_tag = ["e", root.as_str(), "", "root"];
            let parent_tag = ["e", parent.as_str(), "", "reply"];
            let target = ["p", agent.as_str()];
            let mut tags: Vec<&[&str]> = vec![&["h", ROOM], &root_tag, &parent_tag, &target];
            let intent = ["buzz:invocation-intent", "1", &agent];
            if owner_pilot && i == 1 {
                tags.push(&intent);
            }
            let prompt = if continuous {
                task.to_owned()
            } else {
                format!("job {challenge} {task}")
            };
            event = desktop(&user, &prompt, tags);
        }
        if matches!(case, Case::BlockInput | Case::BlockOutput | Case::Pass) {
            b.close(None).await.unwrap();
        } else {
            assert!(receive(&mut b).await.is_err());
        }
    };
    let (r, ()) = tokio::join!(
        async {
            let r = s.listen(seller, &mut out, &gate).await;
            drop(s);
            r
        },
        server
    );
    assert!(r.is_err());
    assert_eq!(gate.slots.running(), 0);
    assert_eq!(
        gate.calls.get(),
        match case {
            Case::Pass if continuous => 4,
            Case::Pass => 3,
            Case::BlockInput => 0,
            _ => 1,
        }
    );
    assert_eq!(
        gate.reviews.get(),
        match case {
            Case::Pass if continuous => 9,
            Case::Pass => 6,
            Case::BlockInput | Case::Revoked => 1,
            _ => 2,
        }
    );
    if gate.calls.get() > 0 {
        let path = gate.path.borrow();
        let jobs = path.parent().unwrap();
        assert_eq!(jobs.file_name().unwrap(), "seller-jobs");
        assert_eq!(jobs.parent().unwrap(), home.path().canonicalize().unwrap());
    }
    assert!(!gate.path.borrow().exists());
    let db = Connection::open(home.path().join("buzz-connector.sqlite3")).unwrap();
    let (total, delivered): (u32, u32) = db
        .query_row(
            "SELECT count(*),sum(delivery='seller-reported') FROM connector_history",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        (total, delivered),
        if continuous {
            (4, 4)
        } else if case == Case::Pass {
            (3, 3)
        } else {
            (1, 0)
        }
    );
}
#[tokio::test]
async fn runtime_three_signed_turns_and_no_hook() {
    timeout(Duration::from_secs(10), scenario(Case::Pass, false))
        .await
        .unwrap()
}
#[tokio::test]
async fn runtime_withholds_on_review_access_or_ack_failure() {
    for c in [
        Case::BlockInput,
        Case::BlockOutput,
        Case::Missing,
        Case::Refused,
        Case::Revoked,
    ] {
        timeout(Duration::from_secs(10), scenario(c, false))
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn owner_pilot_three_signed_turns_and_no_hook() {
    timeout(Duration::from_secs(10), scenario(Case::Pass, true))
        .await
        .unwrap()
}

#[test]
fn desktop_metadata_cannot_retarget_or_replace_thread_authority() {
    let user = Keys::generate();
    let recipient = Keys::generate().public_key().to_hex();
    let root = "ab".repeat(32);
    let reply = "cd".repeat(32);
    let id = Uuid::new_v4().to_string();
    let client = ["client-id", id.as_str()];
    let ms = ["ms", "0"];
    let intent = ["buzz:invocation-intent", "1", recipient.as_str()];
    let check = |thread: bool, extra: &[&[&str]]| {
        let target = ["p", recipient.as_str()];
        let root_tag = ["e", root.as_str(), "", "root"];
        let reply_tag = ["e", reply.as_str(), "", "reply"];
        let mut tags: Vec<&[&str]> = vec![&["h", ROOM], &target];
        if thread {
            tags.push(&root_tag);
            tags.push(&reply_tag);
        }
        tags.extend_from_slice(extra);
        let event = signed(&user, 9, "@expert job challenge", &tags);
        event.verify().unwrap();
        trial::route(&event)
    };
    assert_eq!(check(false, &[&client, &ms]), Some(None));
    assert_eq!(
        check(true, &[&intent, &client, &ms]),
        Some(Some(reply.clone()))
    );
    assert_eq!(check(false, &[&intent, &client, &ms]), None);
    for invalid in [
        &["client-id", "invalid"][..],
        &["client-id", &Uuid::new_v4().to_string()],
        &["ms", "1000"],
        &["ms", "3"],
        &["p", &root],
        &["model", "unexpected"],
        &["buzz:invocation-intent", "1", &root],
        &["buzz:invocation-intent", "2", &recipient],
    ] {
        assert_eq!(check(true, &[&client, &ms, invalid]), None);
    }
    for bad in ["-1", "00", "1000", "+1", ""] {
        assert_eq!(check(false, &[&client, &["ms", bad]]), None);
    }
    assert_eq!(check(false, &[&["client-id", "bad"], &ms]), None);
    assert_eq!(check(false, &[&client]), None);
    assert_eq!(check(false, &[&ms]), None);
}

#[tokio::test]
async fn flat_thread_and_direct_replies_share_one_workspace_for_owner_and_member() {
    for owner in [true, false] {
        timeout(
            Duration::from_secs(10),
            conversation(Case::Pass, owner, true),
        )
        .await
        .unwrap();
    }
}
