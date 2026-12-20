use super::*;
use nostr_sdk::prelude::{EventBuilder, Keys, Kind, Tag};
use tokio::io::DuplexStream;
use tokio_tungstenite::tungstenite::protocol::Role;

const ROOM: &str = "ecba5f2b-0300-4399-8f84-12143aade419";
type Socket = WebSocketStream<DuplexStream>;

fn local_signer() -> (SignerHandle, PublicKey) {
    let dir = tempfile::tempdir().unwrap();
    let home = crate::home::bootstrap(dir.path()).unwrap();
    let signer = signer::existing(dir.path()).unwrap();
    assert_eq!(
        signer.public_key_hex(),
        crate::home::public_key_hex(&home).unwrap()
    );
    let key = PublicKey::from_hex(signer.public_key_hex()).unwrap();
    (signer, key)
}

async fn pair() -> (Socket, Socket) {
    let (a, b) = tokio::io::duplex(128 * 1024);
    (
        WebSocketStream::from_raw_socket(a, Role::Client, None).await,
        WebSocketStream::from_raw_socket(b, Role::Server, None).await,
    )
}
fn signed(k: &Keys, kind: u16, text: &str, tags: &[&[&str]]) -> Event {
    EventBuilder::new(Kind::from(kind), text)
        .tags(tags.iter().map(|t| Tag::parse(t.iter().copied()).unwrap()))
        .sign_with_keys(k)
        .unwrap()
}
#[tokio::test]
async fn challenge_auth_is_bound_to_agent_and_exact_relay() {
    let (mut a, mut b) = pair().await;
    let (signer, key) = local_signer();
    let relay = "wss://example.communities.buzz.xyz";
    let server = async {
        send(&mut b, json!(["AUTH", "challenge-1"])).await.unwrap();
        let m = receive(&mut b).await.unwrap();
        assert_eq!(m[0], "AUTH");
        let e: Event = serde_json::from_value(m[1].clone()).unwrap();
        e.verify().unwrap();
        assert_eq!(e.pubkey, key);
        assert_eq!(e.kind.as_u16(), 22242);
        assert!(has(&e, "relay", relay) && has(&e, "challenge", "challenge-1"));
        send(&mut b, json!(["OK", e.id, true, ""])).await.unwrap();
    };
    let (r, ()) = tokio::join!(identity::authenticate(&mut a, &signer, "example"), server);
    r.unwrap();
}

#[test]
fn replay_survives_reopen_and_budgets_are_rolling() {
    let tmp = tempfile::tempdir().unwrap();
    let claim = |i: usize, t| {
        reserve(
            &mut Connection::open(tmp.path().join("db")).unwrap(),
            &i.to_string(),
            &(i / 10).to_string(),
            t,
        )
        .unwrap()
    };
    assert!(claim(0, 5000));
    assert!(!claim(0, 5001));
    for i in 1..50 {
        assert!(claim(i, 5010))
    }
    assert!(!claim(50, 5020));
    assert!(claim(50, 8601));
    let mut db = Connection::open_in_memory().unwrap();
    for i in 0..10 {
        assert!(reserve(&mut db, &i.to_string(), "a", 5000).unwrap())
    }
    assert!(!reserve(&mut db, "last", "a", 5001).unwrap());
    assert!(reserve(&mut db, "last", "b", 5001).unwrap());
}
async fn roster(ws: &mut Socket, signer: &Keys, agent: &str, allowed: bool) {
    roster_for(ws, signer, agent, allowed, true).await;
}

async fn roster_for(ws: &mut Socket, signer: &Keys, agent: &str, allowed: bool, filtered: bool) {
    let r = receive(ws).await.unwrap();
    let c = receive(ws).await.unwrap();
    assert_eq!(r[2]["kinds"], json!([13534]));
    assert_eq!(
        c[2]["#d"],
        if filtered { json!([ROOM]) } else { Value::Null }
    );
    let member = signed(signer, 13534, "", &[&["member", agent]]);
    let stream = signed(
        signer,
        39002,
        "",
        &[
            &["d", ROOM],
            &["t", "stream"],
            &["p", if allowed { agent } else { "other" }],
        ],
    );
    for (req, e) in [(r, member), (c, stream)] {
        send(ws, json!(["EVENT", req[1], e])).await.unwrap();
        send(ws, json!(["EOSE", req[1]])).await.unwrap();
    }
    for _ in 0..2 {
        let close = receive(ws).await.unwrap();
        assert_eq!(close[0], "CLOSE");
        send(ws, json!(["CLOSED", close[1], ""])).await.unwrap();
    }
}

#[cfg(unix)]
#[tokio::test]
async fn signed_stream_through_hook_and_revocation_before_send() {
    exercise_relay(None, false).await;
    exercise_relay(None, true).await;
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "requires a trusted locally installed text hook"]
async fn local_hook_smoke() {
    let hook = std::env::var("BUZZ_TEST_HOOK").expect("absolute path to local hook executable");
    assert!(std::path::Path::new(&hook).is_absolute());
    exercise_relay(Some(hook), true).await;
}

#[cfg(unix)]
async fn exercise_relay(hook: Option<String>, memory: bool) {
    let (a, mut b) = pair().await;
    let (signer, key) = local_signer();
    let relay = Keys::generate();
    let user = Keys::generate();
    let agent = key.to_hex();
    let stream = Stream::new(key, ROOM.parse().unwrap(), "expert").unwrap();
    let mut session = Session {
        ws: a,
        signer,
        authority: relay.public_key(),
        stream: Some(stream),
        pending: VecDeque::new(),
        serial: 0,
        since: now(),
    };
    let home = tempfile::tempdir().unwrap();
    let capture = home.path().join("input");
    let script = r#"cat >> "$1"; echo '{"status":"done","answer":"Berlin."}'"#;
    let real = hook.is_some();
    let argv = if let Some(cmd) = hook {
        vec![cmd]
    } else {
        vec![
            "/bin/sh".into(),
            "-c".into(),
            script.into(),
            "hook".into(),
            capture.to_str().unwrap().into(),
        ]
    };
    let seller = Seller {
        approval: String::new(),
        gate: None,
        thread_memory: memory,
        idle: Duration::from_secs(crate::home::DEFAULT_SESSION_LIFETIME_SECS),
        home: home.path().into(),
        channel: ROOM.into(),
        handle: "expert".into(),
        execution: Execution::Hook(argv),
    };
    let server = async {
        roster(&mut b, &relay, &agent, true).await;
        let req = receive(&mut b).await.unwrap();
        assert_eq!(req[2]["#p"], json!([agent]));
        assert_eq!(req[2]["#h"], json!([ROOM]));
        let ask = |text| signed(&user, 9, text, &[&["h", ROOM], &["p", &agent]]);
        let q = ask("@expert What is the capital of Germany?");
        for event in [
            ask("no mention"),
            signed(
                &user,
                9,
                "@expert malformed",
                &[&["h", ROOM, "extra"], &["p", &agent]],
            ),
            signed(
                &user,
                9,
                "@expert oversized",
                &[&["h", ROOM], &["p", &agent], &["x", &"a".repeat(33000)]],
            ),
            signed(
                &user,
                9,
                "@expert not here",
                &[
                    &["p", &agent],
                    &["h", "a037c2a1-ff60-4e75-8fa8-3343b8508037"],
                ],
            ),
            q.clone(),
        ] {
            send(&mut b, json!(["EVENT", "mentions", event]))
                .await
                .unwrap();
        }
        for _ in 0..8 {
            send(&mut b, json!(["EVENT", "mentions", q])).await.unwrap();
        }
        send(&mut b, json!(["EOSE", "mentions"])).await.unwrap();
        roster(&mut b, &relay, &agent, true).await;
        roster(&mut b, &relay, &agent, true).await;
        let reply = receive(&mut b).await.unwrap();
        assert_eq!(reply[0], "EVENT");
        let e: Event = serde_json::from_value(reply[1].clone()).unwrap();
        e.verify().unwrap();
        assert_eq!(e.pubkey.to_hex(), agent);
        assert!(!e.tags.iter().any(|t| t.as_slice()[0] == "auth"));
        if real {
            assert!(e.content.contains("Berlin"));
        } else {
            assert_eq!(e.content, "Berlin.");
        }
        assert!(has(&e, "h", ROOM) && has(&e, "e", &q.id.to_hex()));
        send(&mut b, json!(["OK", e.id, true, ""])).await.unwrap();
        // A later replay is not in the queue: the durable claim must still suppress it.
        send(&mut b, json!(["EVENT", "mentions", q])).await.unwrap();
        roster(&mut b, &relay, &agent, true).await;
        let second = signed(
            &user,
            9,
            "@expert Second?",
            &[
                &["h", ROOM],
                &["p", &agent],
                &["e", &q.id.to_hex(), "", "reply"],
            ],
        );
        send(&mut b, json!(["EVENT", "mentions", second]))
            .await
            .unwrap();
        roster(&mut b, &relay, &agent, true).await;
        roster(&mut b, &relay, &agent, false).await;
    };
    let mut log = Vec::new();
    let (result, ()) = timeout(Duration::from_secs(if real { 150 } else { 10 }), async {
        tokio::join!(session.listen(seller, &mut log, &Pass), server)
    })
    .await
    .unwrap();
    assert_eq!(result, Err(DENIED));
    assert_eq!(
        String::from_utf8(log)
            .unwrap()
            .matches("Thread reply accepted")
            .count(),
        1
    );
    if real {
        return;
    }
    let raw = std::fs::read(capture).unwrap();
    let inputs = serde_json::Deserializer::from_slice(&raw)
        .into_iter::<Value>()
        .map(|x| x.unwrap())
        .collect::<Vec<_>>();
    assert_eq!(inputs.len(), 2);
    assert_eq!(inputs[0]["prompt"], "What is the capital of Germany?");
    assert_eq!(inputs[1]["prompt"], "Second?");
    assert!(inputs[0]["history"].is_null());
    assert_eq!(inputs[0]["turn"], 1);
    assert_ne!(inputs[0]["invocation"], inputs[1]["invocation"]);
    assert!(
        inputs
            .iter()
            .all(|v| v["inputs_dir"].is_null() && v["session"] == memory)
    );
    if memory {
        assert_eq!(inputs[0]["job_id"], inputs[1]["job_id"]);
        assert_eq!(inputs[1]["turn"], 2);
        assert_eq!(
            inputs[1]["history"],
            json!([{"turn":1,"status":"done","prompt":"What is the capital of Germany?","answer":"Berlin."}])
        );
    } else {
        assert!(inputs[1]["history"].is_null());
        assert_ne!(inputs[0]["job_id"], inputs[1]["job_id"]);
    }
}

#[tokio::test]
async fn roster_requires_pinned_authority() {
    let (a, mut b) = pair().await;
    let (signer, key) = local_signer();
    let agent = key.to_hex();
    let stream = Stream::new(key, ROOM.parse().unwrap(), "expert").unwrap();
    let mut session = Session {
        ws: a,
        signer,
        authority: Keys::generate().public_key(),
        stream: Some(stream),
        pending: VecDeque::new(),
        serial: 0,
        since: now(),
    };
    let server = async {
        let req = receive(&mut b).await.unwrap();
        let e = signed(&Keys::generate(), 13534, "", &[&["member", &agent]]);
        send(&mut b, json!(["EVENT", req[1], e])).await.unwrap();
    };
    let (access, ()) = tokio::join!(session.access(), server);
    assert_eq!(access, Err(DENIED));
}

#[tokio::test]
async fn ignore_only_acks_for_retired_membership_queries() {
    let (mut a, mut b) = pair().await;
    for id in ["r1", "c1", "r2", "c2"] {
        send(&mut b, json!(["CLOSED", id, ""])).await.unwrap();
    }
    send(&mut b, json!(["EOSE", "mentions"])).await.unwrap();
    assert_eq!(
        receive_after_close(&mut a, 2).await.unwrap(),
        json!(["EOSE", "mentions"])
    );
    for frame in [
        json!(["CLOSED", "mentions", ""]),
        json!(["CLOSED", "mentions", "restricted"]),
        json!(["CLOSED", "r3", ""]),
        json!(["CLOSED", "c3", ""]),
        json!(["CLOSED", "r1", "restricted"]),
        json!(["CLOSED", "c1"]),
        json!(["CLOSED", "r0", ""]),
        json!(["CLOSED", "r01", ""]),
        json!(["CLOSED", "unknown", ""]),
    ] {
        send(&mut b, frame).await.unwrap();
        send(&mut b, json!(["EOSE", "mentions"])).await.unwrap();
        assert!(receive_after_close(&mut a, 2).await.is_err());
        assert_eq!(receive(&mut a).await.unwrap()[0], "EOSE");
    }
}

#[test]
fn memory_is_author_and_thread_local_bounded_and_expires() {
    let agent = Keys::generate();
    let user = Keys::generate();
    let author = user.public_key();
    let stream = Stream::new(agent.public_key(), ROOM.parse().unwrap(), "expert").unwrap();
    let idle = Duration::from_secs(crate::home::SessionsConfig::default().lifetime_secs);
    assert_eq!(idle.as_secs(), 21600);
    let mut memory = ThreadMemory::new(idle);
    let at = Instant::now();
    let ask = |i: u32, root: &str| {
        let e = signed(
            &user,
            9,
            &format!("@expert ask {i}"),
            &[
                &["h", ROOM],
                &["p", &agent.public_key().to_hex()],
                &["e", root, "", "reply"],
            ],
        );
        stream.question(&e).unwrap()
    };
    let root = "12".repeat(32);
    for i in 0..5 {
        let now = at + Duration::from_secs(i as u64 * 18000);
        let q = ask(i, &root);
        let current = memory.next(&q, author, now);
        assert_eq!(current.turn, i + 1);
        assert_eq!(current.history.turns.len(), i as usize);
        memory.confirmed(current, q.prompt, format!("answer {i}"), now);
    }
    let last = at + Duration::from_secs(72000);
    let q = ask(6, &root);
    assert_eq!(memory.next(&q, Keys::generate().public_key(), last).turn, 1);
    assert_eq!(memory.next(&ask(6, &"34".repeat(32)), author, last).turn, 1);
    assert_eq!(
        memory
            .next(&q, author, last + idle - Duration::from_secs(1))
            .turn,
        6
    );
    // An unconfirmed turn never refreshes idle lifetime.
    assert_eq!(memory.next(&q, author, last + idle).turn, 1);
    assert!(memory.parked.is_empty());
}

#[test]
fn thread_session_respects_home_config() {
    let dir = tempfile::tempdir().unwrap();
    for (config, expected) in [
        ("", Some(21600)),
        ("[sessions]\nlifetime_secs = 60", Some(60)),
        ("[sessions]\nenabled = false", None),
    ] {
        std::fs::write(
            dir.path().join("config.toml"),
            format!("[agents.test]\nhook = ['/bin/false']\n{config}"),
        )
        .unwrap();
        let seller =
            Seller::from_home(dir.path().into(), "test", ROOM.into(), "expert".into()).unwrap();
        assert!(!seller.thread_memory);
        let seller = seller.with_thread_memory(true);
        assert_eq!(
            seller.thread_memory.then_some(seller.idle.as_secs()),
            expected
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn agent_profile_needs_roster_ack_and_signed_readback() {
    let (ws, mut peer) = pair().await;
    let (signer, key) = local_signer();
    let relay = Keys::generate();
    let mut session = Session {
        ws,
        signer,
        authority: relay.public_key(),
        stream: None,
        pending: VecDeque::new(),
        since: now(),
        serial: 0,
    };
    assert!(
        identity::profile(&session.signer, "bad handle")
            .await
            .is_err()
    );
    let server = async {
        roster_for(&mut peer, &relay, &key.to_hex(), true, false).await;
        let req = receive(&mut peer).await.unwrap();
        assert_eq!(req[2]["authors"], json!([key.to_hex()]));
        send(&mut peer, json!(["EOSE", req[1]])).await.unwrap();
        assert_eq!(receive(&mut peer).await.unwrap()[0], "CLOSE");
        send(&mut peer, json!(["CLOSED", "profile", ""]))
            .await
            .unwrap();
        let event = receive(&mut peer).await.unwrap();
        let e: Event = serde_json::from_value(event[1].clone()).unwrap();
        e.verify().unwrap();
        assert_eq!(e.pubkey, key);
        assert!(e.tags.is_empty());
        assert_eq!(e.kind, Kind::Metadata);
        assert_eq!(
            serde_json::from_str::<Value>(&e.content).unwrap(),
            json!({"name":"helper","display_name":"helper","is_agent":true})
        );
        send(&mut peer, json!(["OK", e.id, true, ""]))
            .await
            .unwrap();
        for _ in 0..2 {
            let req = receive(&mut peer).await.unwrap();
            send(&mut peer, json!(["EVENT", req[1], e])).await.unwrap();
            send(&mut peer, json!(["EOSE", req[1]])).await.unwrap();
        }
    };
    let client = async {
        session.publish_profile("helper").await.unwrap();
        assert_eq!(
            session.ensure_profile("other").await,
            Err("existing Buzz profile differs; not overwriting")
        );
    };
    tokio::join!(server, client);
}

struct Pass;
impl Screening for Pass {
    fn capacity(&self) -> Arc<tokio::sync::Semaphore> {
        Arc::new(tokio::sync::Semaphore::new(1))
    }
    async fn allow(&self, _: &SignerHandle, event: Event) -> bool {
        crate::review::team::Request::message(event).is_ok()
    }
}

#[cfg(unix)]
#[tokio::test]
async fn two_relays_one_signer_screen_both_directions_and_isolate_failures() {
    struct Filter(Arc<tokio::sync::Semaphore>);
    impl Screening for Filter {
        fn capacity(&self) -> Arc<tokio::sync::Semaphore> {
            self.0.clone()
        }
        async fn allow(&self, _: &SignerHandle, event: Event) -> bool {
            event.verify().unwrap();
            !event.content.contains("blocked")
        }
    }
    let gate = Filter(Arc::new(tokio::sync::Semaphore::new(2)));
    let home = tempfile::tempdir().unwrap();
    let (signer, key) = local_signer();
    let user = Keys::generate();
    let ready = tokio::sync::Barrier::new(2);
    let disconnected = tokio::sync::Notify::new();
    let run = |name: &'static str| {
        let signer = signer.clone();
        let (gate, ready, disconnected, home, user) =
            (&gate, &ready, &disconnected, home.path(), &user);
        async move {
            let (ws, mut peer) = pair().await;
            let relay = Keys::generate();
            let agent = key.to_hex();
            let mut session = Session {
                ws,
                signer,
                authority: relay.public_key(),
                stream: Stream::new(key, ROOM.parse().unwrap(), "expert"),
                pending: VecDeque::new(),
                serial: 0,
                since: now(),
            };
            let capture = home.join(name);
            let seller = Seller {
                approval: String::new(),
                gate: None,
                thread_memory: true,
                idle: Duration::from_secs(600),
                home: home.into(),
                channel: ROOM.into(),
                handle: "expert".into(),
                execution: Execution::Hook(vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    r#"input=$(cat); echo "$input" >> "$1"
case "$input" in *refuse*) answer=blocked;; *) answer=$2;; esac
printf '{"status":"done","answer":"%s"}' "$answer""#
                        .into(),
                    "hook".into(),
                    capture.to_str().unwrap().into(),
                    name.into(),
                ]),
            };
            let server = async {
                roster(&mut peer, &relay, &agent, true).await;
                let req = receive(&mut peer).await.unwrap();
                assert_eq!(req[1], "mentions");
                send(&mut peer, json!(["EOSE", "mentions"])).await.unwrap();
                ready.wait().await;
                if name == "beta" {
                    disconnected.notified().await;
                }
                for prompt in ["blocked", "refuse", "ok"] {
                    let q = signed(
                        user,
                        9,
                        &format!("@expert {name} {prompt}"),
                        &[&["h", ROOM], &["p", &agent]],
                    );
                    send(&mut peer, json!(["EVENT", "mentions", q]))
                        .await
                        .unwrap();
                    roster(&mut peer, &relay, &agent, true).await;
                    if prompt != "ok" {
                        continue;
                    }
                    roster(&mut peer, &relay, &agent, true).await;
                    let msg = receive(&mut peer).await.unwrap();
                    let reply: Event = serde_json::from_value(msg[1].clone()).unwrap();
                    reply.verify().unwrap();
                    assert_eq!(reply.pubkey, key);
                    assert!(has(&reply, "e", &q.id.to_hex()));
                    assert_eq!(reply.content, name);
                    send(&mut peer, json!(["OK", reply.id, true, ""]))
                        .await
                        .unwrap();
                }
                peer.close(None).await.unwrap();
            };
            let mut log = Vec::new();
            let (result, ()) = tokio::join!(session.listen(seller, &mut log, gate), server);
            assert!(result.is_err());
            let input = std::fs::read_to_string(capture).unwrap();
            assert!(!input.contains("blocked"));
            assert!(
                input.contains(&format!("{name} refuse")) && input.contains(&format!("{name} ok"))
            );
            assert_eq!(
                String::from_utf8(log)
                    .unwrap()
                    .matches("Thread reply accepted")
                    .count(),
                1
            );
            if name == "alpha" {
                disconnected.notify_one();
            }
        }
    };
    timeout(Duration::from_secs(15), async {
        tokio::join!(run("alpha"), run("beta"));
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn production_gate_rejects_missing_consent_and_unpinned_reviewers() {
    let (signer, _) = local_signer();
    let msg = signed(&Keys::generate(), 9, "question", &[&["h", ROOM]]);
    let mut config = crate::home::MaxplayerConfig::default();
    assert!(!config.review.buzz_messages);
    let client = crate::relay_transport::client(Keys::generate());
    assert!(
        !Gate::new(config.clone(), client.clone())
            .allow(&signer, msg.clone())
            .await
    );
    config.review.buzz_messages = true;
    config.review.reviewers.clear();
    assert!(!Gate::new(config, client).allow(&signer, msg).await);
}

#[cfg(unix)]
#[test]
fn only_a_current_admin_can_activate_the_named_community_and_stream() {
    let agent = Keys::generate().public_key();
    let admin = Keys::generate();
    let server = Keys::generate();
    let actor = admin.public_key().to_hex();
    let event = signed(
        &admin,
        9,
        "@expert enable screening trial",
        &[&["h", ROOM], &["p", &agent.to_hex()]],
    );
    let streams = BTreeSet::from([ROOM.parse().unwrap()]);
    let roster = |role| signed(&server, 13534, "", &[&["member", &actor, role]]);
    let check = |msg: &Event, r: &Event, rooms: &BTreeSet<Uuid>, slug: &str, since: u64| {
        activation_channel(msg, agent, r, rooms, slug, "expert", since)
    };
    for role in ["admin", "owner"] {
        assert_eq!(
            check(&event, &roster(role), &streams, "trial", 0),
            Some(ROOM.parse().unwrap())
        );
    }
    let r = roster("owner");
    let scope = activation_scope("trial", true);
    let job = signed(
        &admin,
        9,
        "@expert enable screening marketplace trial",
        &[&["h", ROOM], &["p", &agent.to_hex()]],
    );
    assert!(check(&event, &r, &streams, &scope, 0).is_none());
    assert!(check(&job, &r, &streams, "trial", 0).is_none());
    assert!(check(&job, &r, &streams, &scope, 0).is_some());
    assert!(check(&event, &roster("member"), &streams, "trial", 0).is_none());
    assert!(check(&event, &r, &streams, "other", 0).is_none());
    assert!(check(&event, &r, &BTreeSet::new(), "trial", 0).is_none());
    assert!(check(&event, &r, &streams, "trial", now() + 1).is_none());
    let mut forged = event;
    forged.content.push(' ');
    assert!(check(&forged, &r, &streams, "trial", 0).is_none());
}

#[cfg(unix)]
#[test]
fn market_requires_explicit_free_docker_acp_and_no_hook_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let config = r#"
[seller]
agents = ["opencode"]
git_remote = "https://example.org"
rate_sats = 0
takes_no_payment = true
[sandbox]
mode = "docker"
image = "test"
network = "buzz-jobs"
container_delivery = true
"#;
    let load = |raw: &str| {
        std::fs::write(dir.path().join("config.toml"), raw).unwrap();
        Seller::from_home(
            dir.path().into(),
            "market:opencode",
            ROOM.into(),
            "expert".into(),
        )
    };
    let cfg = crate::home::parse_config_toml(config).unwrap();
    let allowed = |private, free, amount, hook, chosen: &str| {
        super::super::market::can_execute(
            &cfg,
            private,
            free,
            amount,
            hook,
            Some("opencode"),
            Some(chosen),
        )
    };
    assert!(allowed(true, true, 0, false, "opencode"));
    assert!(!allowed(false, true, 0, false, "opencode"));
    assert!(!allowed(true, false, 0, false, "opencode"));
    assert!(!allowed(true, true, 1, false, "opencode"));
    assert!(!allowed(true, true, 0, true, "opencode"));
    assert!(!allowed(true, true, 0, false, "other"));
    assert!(load(&format!("{config}\n[sessions]\nenabled = false")).is_err());
    for invalid in [
        "host",
        "container:other",
        "bridge",
        "default",
        "none",
        "name,alias=host",
        " host ",
    ] {
        assert!(
            load(&config.replace("buzz-jobs", invalid)).is_err(),
            "{invalid}"
        );
    }
    let s = load(config).unwrap().with_thread_memory(true);
    assert!(load(&config.replace("network = \"buzz-jobs\"", "")).is_err());
    assert!(load(&format!("{config}\nforward_env = ['UNTRUSTED_SECRET']")).is_err());
    assert!(matches!(s.execution,Execution::Market(ref h) if h=="opencode"));
    assert!(!s.thread_memory);
    assert!(load(&config.replace("takes_no_payment = true", "takes_no_payment = false")).is_err());
    assert!(
        load(&config.replace("container_delivery = true", "container_delivery = false")).is_err()
    );
    assert!(load(&config.replace("opencode", "other")).is_err());
    assert!(
        load(&format!(
            "{config}\n[agents.opencode]\nhook = ['/bin/false']"
        ))
        .is_err()
    );
}

#[tokio::test]
async fn market_roster_denies_revoked_stream_even_while_still_a_member() {
    let (a, mut b) = pair().await;
    let (signer, key) = local_signer();
    let authority = Keys::generate();
    let mut session = Session {
        ws: a,
        signer,
        authority: authority.public_key(),
        stream: Some(Stream::new(key, ROOM.parse().unwrap(), "expert").unwrap()),
        pending: VecDeque::new(),
        serial: 0,
        since: now(),
    };
    let agent = key.to_hex();
    let (access, ()) = tokio::join!(session.roster(), roster(&mut b, &authority, &agent, false));
    assert!(matches!(access, Err(DENIED)));
}
