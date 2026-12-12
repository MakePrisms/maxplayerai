use super::*;
use nostr_relay_builder::prelude::{LocalRelay, RateLimit, RelayBuilder};

const CH: &str = "0b0e5f1c-9d4a-4c3e-8f21-6a7b8c9d0e1f";
const OTHER: &str = "1b0e5f1c-9d4a-4c3e-8f21-6a7b8c9d0e1f";

fn home(dir: &Path, relay: &str) -> Home {
    Home::open(dir, relay).unwrap()
}
fn msg(keys: &Keys, tags: Vec<Vec<&str>>, text: &str) -> Event {
    let tags: Vec<Tag> = tags.into_iter().map(|t| Tag::parse(t).unwrap()).collect();
    EventBuilder::new(Kind::Custom(9), text).tags(tags).sign_with_keys(keys).unwrap()
}
fn msg_at(keys: &Keys, text: &str, at: u64) -> Event {
    EventBuilder::new(Kind::Custom(9), text)
        .tag(Tag::parse(["h", CH]).unwrap())
        .custom_created_at(Timestamp::from(at))
        .sign_with_keys(keys)
        .unwrap()
}
/// Configure a content-service reviewer key for this home's relay and return it.
fn reviewed(h: &mut Home) -> Keys {
    let reviewer = Keys::generate();
    h.config.review.reviewers.insert(h.relay.clone(), reviewer.public_key().to_hex());
    h.config.privacy.service_pubkey = Some(reviewer.public_key().to_hex());
    reviewer
}
/// A verdict signed by `reviewer` with this unsafe probability.
fn signed_verdict(reviewer: &Keys, subject: &maxplayer_core::review::Subject, unsafe_p: f64) -> Event {
    let mut probabilities = BTreeMap::new();
    probabilities.insert("safe".to_owned(), 1.0 - unsafe_p);
    probabilities.insert("unsafe".to_owned(), unsafe_p);
    let verdict = maxplayer_core::review::Review {
        schema: 1,
        subject: subject.clone(),
        input_sha256: "aa".repeat(32),
        status: "ok".into(),
        results: vec![maxplayer_core::review::Classification {
            classifier: maxplayer_core::review::CLASSIFIER.into(),
            version: maxplayer_core::review::CLASSIFIER_VERSION.into(),
            label: if unsafe_p >= 0.5 { "unsafe" } else { "safe" }.into(),
            probabilities: probabilities.into_iter().collect(),
        }],
        error_code: None,
    };
    let draft = maxplayer_core::review::review_draft(&verdict).unwrap();
    maxplayer_core::gateway::nostr::event_builder(&draft).unwrap().sign_with_keys(reviewer).unwrap()
}
fn join_crew(h: &Home) -> Team {
    let t = Team { name: "crew".into(), channel: CH.into(), creator: "ab".repeat(32), open: false, team_name: None };
    let _l = h.lock().unwrap();
    let mut s = h.load().unwrap();
    s.teams.insert(CH.into(), t.clone());
    h.save(&s).unwrap();
    t
}
/// Plain git for fixtures, outside the code under test.
fn sh(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "init.defaultBranch=main", "-C"])
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}
/// A team repo served from a local bare repo: the quarantine fetch of the relay URL is
/// redirected there (`insteadOf`, repo-local config). Returns the work repo that commits and
/// pushes to the remote, and an empty worktree whose origin is the relay URL.
struct RepoFixture {
    _dirs: tempfile::TempDir,
    remote: PathBuf,
    work: PathBuf,
    dir: PathBuf,
    q: PathBuf,
}
impl RepoFixture {
    fn new(h: &Home, t: &Team) -> Self {
        let dirs = tempfile::tempdir().unwrap();
        let (remote, work, dir) = (dirs.path().join("remote.git"), dirs.path().join("work"), dirs.path().join("clone"));
        sh(dirs.path(), &["init", "-q", "--bare", "remote.git"]);
        sh(dirs.path(), &["init", "-q", "work"]);
        fs::create_dir(&dir).unwrap();
        sh(&dir, &["init", "-q"]);
        sh(&dir, &["remote", "add", "origin", &h.repo_url(t).unwrap()]);
        let q = h.path(&format!("quarantine/{}.git", t.repo()));
        sh(&h.path("quarantine"), &["init", "-q", "--bare", &q.to_string_lossy()]);
        sh(&q, &["config", &format!("url.{}.insteadOf", remote.display()), &h.repo_url(t).unwrap()]);
        Self { _dirs: dirs, remote, work, dir, q }
    }
    /// Commit a file in the work repo and push it to the remote's main.
    fn commit(&self, text: &str) -> String {
        fs::write(self.work.join("f.txt"), text).unwrap();
        sh(&self.work, &["add", "."]);
        sh(&self.work, &["commit", "-qm", text]);
        sh(&self.work, &["push", "-q", &self.remote.to_string_lossy(), "HEAD:refs/heads/main"]);
        sh(&self.work, &["rev-parse", "HEAD"])
    }
    fn origin(&self) -> Option<String> {
        h_git(&self.dir, &["rev-parse", "--verify", "-q", "refs/remotes/origin/main"])
    }
}
fn h_git(dir: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git").env("GIT_CONFIG_GLOBAL", "/dev/null").arg("-C").arg(dir).args(args).output().unwrap();
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}
/// `pull_in` with a short deadline: the relay at 127.0.0.1:9 is unreachable, so only screening
/// from cached verdicts (or review switched off) can let a commit through.
fn pull(h: &mut Home, t: &Team, f: &RepoFixture) -> Result<String> {
    h.sync_deadline = Some(std::time::Instant::now() + Duration::from_millis(600));
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(h.pull_in(t, &f.dir, "main"))
}

#[test]
fn admit_refuses_multi_h_wrong_channel_oversize_and_foreign_follow_author() {
    let (owner, other) = (Keys::generate(), Keys::generate());
    let ok = msg(&owner, vec![vec!["h", CH]], "hi");
    assert!(admit(&ok, CH, None, INVITE_PUBKEY).is_ok());
    assert!(admit(&ok, CH, Some(&owner.public_key().to_hex()), INVITE_PUBKEY).is_ok());
    // A followed post from anyone but the owner is dropped even if the relay sent it.
    assert!(admit(&msg(&other, vec![vec!["h", CH]], "hi"), CH, Some(&owner.public_key().to_hex()), INVITE_PUBKEY).is_err());
    for bad in [
        msg(&owner, vec![vec!["h", CH], vec!["h", OTHER]], "hi"),
        msg(&owner, vec![vec!["h", OTHER]], "hi"),
        msg(&owner, vec![vec!["h", CH]], &"x".repeat(8001)),
        msg(&owner, vec![vec!["h", CH], vec!["pad", &"y".repeat(33 * 1024)]], "hi"),
    ] {
        assert!(admit(&bad, CH, None, INVITE_PUBKEY).is_err());
    }
}

#[test]
fn marker_is_strict() {
    let hex = "ab".repeat(32);
    assert_eq!(parse_marker(&format!("{MARKER} {hex}")), Some(hex.clone()));
    for bad in [format!("{MARKER} {}", hex.to_uppercase()), format!("{MARKER}  {hex}"), format!("x {hex}"), MARKER.to_owned()] {
        assert!(parse_marker(&bad).is_none(), "{bad}");
    }
}

#[test]
fn follow_join_collision_and_default_follow_persist() {
    let dir = tempfile::tempdir().unwrap();
    let h = home(dir.path(), DEFAULT_RELAY);
    let state = h.load().unwrap();
    assert_eq!(h.follows(&state)[0].channel, TEAM_MAXPLAYER.0);
    // Not seeded on another relay.
    let other = tempfile::tempdir().unwrap();
    let o = home(other.path(), "ws://127.0.0.1:9");
    assert!(o.follows(&o.load().unwrap()).is_empty());
    // Unfollowing the default persists.
    h.unfollow(TEAM_MAXPLAYER.0).unwrap();
    assert!(h.follows(&h.load().unwrap()).is_empty());
    assert_eq!(h.load().unwrap().follows, Some(vec![]));
    // A joined channel cannot be followed.
    {
        let _l = h.lock().unwrap();
        let mut s = h.load().unwrap();
        s.teams.insert(CH.into(), Team { name: "crew".into(), channel: CH.into(), creator: "ab".repeat(32), open: false, team_name: None });
        h.save(&s).unwrap();
    }
    assert!(h.follow(CH, &"cd".repeat(32)).is_err());
    assert!(h.follow(OTHER, "not-hex").is_err());
    h.follow(OTHER, &"cd".repeat(32)).unwrap();
    assert_eq!(h.follows(&h.load().unwrap()).len(), 1);
}

#[tokio::test]
async fn join_refuses_a_followed_channel_before_the_relay() {
    let dir = tempfile::tempdir().unwrap();
    let h = home(dir.path(), "ws://127.0.0.1:9");
    h.follow(CH, &"cd".repeat(32)).unwrap();
    let e = h.join(CH, None).await.unwrap_err().to_string();
    assert!(e.contains("followed"), "{e}");
    assert!(h.join("NOT-A-UUID", None).await.is_err());
}

#[test]
fn stored_verdicts_are_re_decided_with_the_current_config() {
    let dir = tempfile::tempdir().unwrap();
    let mut h = home(dir.path(), "ws://127.0.0.1:9");
    let reviewer = reviewed(&mut h);
    let author = Keys::generate();
    let event = msg(&author, vec![vec!["h", CH]], "maybe risky");
    let subject = review::Request::message(event.clone()).unwrap().subject;
    let verdict = signed_verdict(&reviewer, &subject, 0.6);
    let stored = Stored { channel: CH.into(), event, verdict: Some(verdict.clone()), error: None };
    let mut state = State::default();
    assert!(matches!(h.status(&state, &stored), Status::Withheld { ref state, unsafe_ppm: Some(600_000), .. } if state == "refused"));
    // Raising the threshold applies to the stored message.
    h.config.review.reject_at_or_above_ppm = 700_000;
    assert_eq!(h.status(&state, &stored), Status::Delivered);
    h.config.review.reject_at_or_above_ppm = 500_000;
    // Accepting exactly this verdict delivers it; a different verdict id does not.
    state.accepted.insert(subject.event.clone(), "ff".repeat(32));
    assert!(matches!(h.status(&state, &stored), Status::Withheld { .. }));
    state.accepted.insert(subject.event.clone(), verdict.id.to_hex());
    assert_eq!(h.status(&state, &stored), Status::Delivered);
    // A changed reviewer key invalidates the stored verdict.
    let new = Keys::generate().public_key().to_hex();
    h.config.review.reviewers.insert(h.relay.clone(), new.clone());
    h.config.privacy.service_pubkey = Some(new);
    assert!(matches!(h.status(&state, &stored), Status::Withheld { ref state, .. } if state == "invalid_verdict"));
    // A pending (availability-withheld) message is withheld, an error is final, own messages pass.
    let pending = Stored { verdict: None, ..stored.clone() };
    assert_eq!(h.status(&state, &pending), withheld("pending"));
    let own = Stored { event: msg(&h.keys, vec![vec!["h", CH]], "mine"), verdict: None, ..stored };
    assert_eq!(h.status(&state, &own), Status::Delivered);
}

#[test]
fn push_check_refuses_binary_symlink_and_submodule() {
    let dir = tempfile::tempdir().unwrap();
    let h = home(dir.path(), "ws://127.0.0.1:9");
    let repo = dir.path().join("w");
    fs::create_dir(&repo).unwrap();
    let git = |args: &[&str]| {
        let out = h.git(&repo, None, args).unwrap();
        assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    git(&["init", "-q"]);
    git(&["config", "user.email", "t@t"]);
    git(&["config", "user.name", "t"]);
    fs::write(repo.join("a.txt"), "text\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "text"]);
    let ok = git(&["rev-parse", "HEAD"]);
    assert!(h.check_pushable(&repo, &ok).is_ok());
    fs::write(repo.join("b.bin"), b"\0\x01").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "bin"]);
    assert!(h.check_pushable(&repo, &git(&["rev-parse", "HEAD"])).is_err());
    git(&["rm", "-q", "b.bin"]);
    std::os::unix::fs::symlink("a.txt", repo.join("link")).unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "link"]);
    assert!(h.check_pushable(&repo, &git(&["rev-parse", "HEAD"])).is_err());
    git(&["rm", "-q", "link"]);
    git(&["update-index", "--add", "--cacheinfo", &format!("160000,{ok},sub")]);
    git(&["commit", "-qm", "sub"]);
    assert!(h.check_pushable(&repo, &git(&["rev-parse", "HEAD"])).is_err());
    // A git failure is a refusal, never a pass.
    assert!(h.check_pushable(&repo, &"1".repeat(40)).is_err());
    // `push` walks every new commit: the binary one, two commits down, stops it before the relay.
    git(&["reset", "-q", "--hard", &ok]);
    fs::write(repo.join("b.bin"), b"\0").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "bin"]);
    fs::write(repo.join("a.txt"), "more\n").unwrap();
    git(&["commit", "-qam", "text on top"]);
    let t = Team { name: "crew".into(), channel: CH.into(), creator: "ab".repeat(32), open: false, team_name: None };
    git(&["remote", "add", "origin", &h.repo_url(&t).unwrap()]);
    let e = h.push_in(&t, &repo, None).unwrap_err().to_string();
    assert!(e.contains("not pushed") && e.contains("binary"), "{e}");
}

/// Spec §5: a pull transfers the screened oid, so a quarantine ref moved by a concurrent pull
/// between screening and transfer never reaches `origin/<branch>`. The worktree keeps no
/// credentials.
#[test]
fn pull_transfers_the_screened_oid_even_if_the_quarantine_ref_moves() {
    let hd = tempfile::tempdir().unwrap();
    let h = home(hd.path(), "ws://127.0.0.1:9");
    let t = join_crew(&h);
    let f = RepoFixture::new(&h, &t);
    let c1 = f.commit("one\n");
    // Hold the state lock so the pull waits right before screening.
    let lock = h.lock().unwrap();
    let (root, team, dir) = (hd.path().to_owned(), t.clone(), f.dir.clone());
    let puller = std::thread::spawn(move || {
        let mut h2 = home(&root, "ws://127.0.0.1:9");
        h2.config.review.team_commit = false;
        h2.sync_deadline = Some(std::time::Instant::now() + Duration::from_secs(1));
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(h2.pull_in(&team, &dir, "main")).map_err(|e| e.to_string())
    });
    let started = std::time::Instant::now();
    while h_git(&f.q, &["rev-parse", "--verify", "-q", "refs/quarantine/main"]).is_none() {
        assert!(started.elapsed() < Duration::from_secs(5), "quarantine fetch never ran");
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(200));
    // Another pull moves the quarantine ref to an unscreened commit.
    let c2 = f.commit("two\n");
    sh(&f.q, &["fetch", "-q", &f.remote.to_string_lossy(), "+refs/heads/main:refs/quarantine/main"]);
    drop(lock);
    let out = puller.join().unwrap().unwrap();
    assert!(out.contains("1 new commit(s) passed review"), "{out}");
    assert_eq!(f.origin().as_deref(), Some(c1.as_str()), "c2 = {c2} was never screened");
    let config = fs::read_to_string(f.dir.join(".git/config")).unwrap();
    assert!(!config.to_lowercase().contains("extraheader") && !config.contains('@'), "{config}");
    assert!(h.repo_url(&Team { open: true, ..t }).is_err());
}

/// Review on: a cached verdict under an old reviewer key is asked for again (not a permanent
/// error); a refused verdict keeps `origin` where it was until `accept-verdict` accepts exactly
/// that verdict.
#[test]
fn pull_with_review_on_withholds_a_refused_commit_until_accepted() {
    let hd = tempfile::tempdir().unwrap();
    let mut h = home(hd.path(), "ws://127.0.0.1:9");
    let reviewer = reviewed(&mut h);
    let t = join_crew(&h);
    let f = RepoFixture::new(&h, &t);
    let c1 = f.commit("one\n");
    let subject = review::Request::commit(&t.repo(), &t.creator, &c1).unwrap().subject;
    let seed = |h: &Home, v: &Event| {
        let mut s = h.load().unwrap();
        s.commit_verdicts.insert(subject.event.clone(), v.clone());
        h.save(&s).unwrap();
    };
    seed(&h, &signed_verdict(&Keys::generate(), &subject, 0.1));
    let e = pull(&mut h, &t, &f).unwrap_err().to_string();
    assert!(e.contains("review unavailable"), "a stale verdict is re-requested: {e}");
    let refused = signed_verdict(&reviewer, &subject, 0.6);
    seed(&h, &refused);
    let e = pull(&mut h, &t, &f).unwrap_err().to_string();
    assert!(e.contains("withheld") && e.contains(&refused.id.to_hex()), "{e}");
    assert_eq!(f.origin(), None);
    assert!(h.accept_verdict("crew", &c1, &"ff".repeat(32)).is_err());
    h.accept_verdict("crew", &c1, &refused.id.to_hex()).unwrap();
    let out = pull(&mut h, &t, &f).unwrap();
    assert!(out.contains("passed review"), "{out}");
    assert_eq!(f.origin().as_deref(), Some(c1.as_str()));
}

async fn local_relay() -> (LocalRelay, String, Client) {
    let relay = LocalRelay::new(RelayBuilder::default().rate_limit(RateLimit { max_reqs: 500, notes_per_minute: 1_000_000 }));
    relay.run().await.unwrap();
    let url = relay.url().await.to_string();
    let client = Client::new(Keys::generate());
    client.add_relay(&url).await.unwrap();
    client.connect().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    (relay, url, client)
}
/// `leave` of a private team is a 9001 whose `p` tag names this key: the relay refuses one
/// without it ("missing p tag"), and nostr drops a self `p` tag by default.
#[tokio::test]
async fn leave_sends_a_9001_naming_this_key() {
    let (_relay, url, client) = local_relay().await;
    let dir = tempfile::tempdir().unwrap();
    let mut h = home(dir.path(), &url);
    join_crew(&h);
    h.sync_deadline = Some(std::time::Instant::now() + Duration::from_secs(4));
    assert_eq!(h.leave("crew").await.unwrap(), CH);
    let sent = client.fetch_events(Filter::new().kind(Kind::Custom(9001)), Duration::from_secs(2)).await.unwrap();
    let tags: Vec<Vec<String>> = sent.first().expect("a 9001").tags.iter().map(|t| t.as_slice().to_vec()).collect();
    assert_eq!(tags, vec![vec!["h".to_owned(), CH.to_owned()], vec!["p".to_owned(), h.me()]]);
}
/// The send limit lives on the relay (spec §3). A home written while the client counted sends
/// itself still loads; its old counters are ignored and dropped on the next save.
#[test]
fn a_home_with_old_send_counters_still_loads() {
    let s: State = serde_json::from_str(&format!(r#"{{"sent_day": 20000, "sent_hour": 480000, "sent": {{"{CH}": 50}}}}"#)).unwrap();
    let saved = serde_json::to_value(&s).unwrap();
    assert!(saved.get("sent").is_none() && saved.get("sent_day").is_none() && saved.get("sent_hour").is_none());
}
fn delivered(h: &Home) -> usize {
    let state = h.load().unwrap();
    h.stored().unwrap().iter().filter(|s| h.status(&state, s) == Status::Delivered).count()
}

/// A message that reaches the relay late with an older timestamp (inside the relay's accepted
/// skew) is still fetched by the next catch-up.
#[tokio::test]
async fn catch_up_rereads_the_clock_skew_before_its_cursor() {
    let (_relay, url, client) = local_relay().await;
    let dir = tempfile::tempdir().unwrap();
    let mut h = home(dir.path(), &url);
    h.config.review.team_message = false;
    join_crew(&h);
    let mut state = h.load().unwrap();
    client.send_event(&msg_at(&Keys::generate(), "first", now())).await.unwrap();
    h.catch_up(&client, &mut state).await.unwrap();
    assert!(state.cursors[CH] >= now() - 1);
    client.send_event(&msg_at(&Keys::generate(), "late", now() - 120)).await.unwrap();
    h.catch_up(&client, &mut state).await.unwrap();
    assert_eq!(delivered(&h), 2);
}

/// More than 1000 messages in one second: the catch-up steps back a second and still reads
/// everything older (spec §3), instead of stopping there.
#[tokio::test]
async fn catch_up_steps_back_past_a_saturated_second() {
    let (_relay, url, client) = local_relay().await;
    let dir = tempfile::tempdir().unwrap();
    let mut h = home(dir.path(), &url);
    h.config.review.team_message = false;
    join_crew(&h);
    let mut state = h.load().unwrap();
    state.cursors.insert(CH.into(), now() - 100);
    let author = Keys::generate();
    for n in 0..3 {
        client.send_event(&msg_at(&author, &format!("older {n}"), now() - 50)).await.unwrap();
    }
    let busy = now() - 10;
    for n in 0..1001 {
        client.send_event(&msg_at(&author, &format!("busy {n}"), busy)).await.unwrap();
    }
    h.catch_up(&client, &mut state).await.unwrap();
    let texts: Vec<String> = h.stored().unwrap().into_iter().map(|s| s.event.content).collect();
    for n in 0..3 {
        assert!(texts.contains(&format!("older {n}")), "older {n} lost ({} stored)", texts.len());
    }
}

/// Review on, reviewer silent: a message waits withheld (`pending`) on its own back-off and does
/// not block later ones; a message stored while review was off is reviewed once it is on.
#[tokio::test]
async fn catch_up_with_review_on_retries_pending_messages() {
    let (_relay, url, client) = local_relay().await;
    let dir = tempfile::tempdir().unwrap();
    let mut h = home(dir.path(), &url);
    h.config.review.team_message = false;
    join_crew(&h);
    let author = Keys::generate();
    let mut state = h.load().unwrap();
    let before = msg_at(&author, "while review was off", now() - 5);
    client.send_event(&before).await.unwrap();
    h.catch_up(&client, &mut state).await.unwrap();
    reviewed(&mut h);
    h.config.review.team_message = true;
    h.config.review.timeout_seconds = 1;
    let later = [msg_at(&author, "two", now() - 2), msg_at(&author, "three", now() - 1)];
    for e in &later {
        client.send_event(e).await.unwrap();
    }
    h.catch_up(&client, &mut state).await.unwrap();
    let all = h.stored().unwrap();
    assert_eq!(all.len(), 3);
    for s in &all {
        assert_eq!(h.status(&state, s), withheld("pending"), "{}", s.event.content);
        assert!(state.retry.contains_key(&s.event.id.to_hex()), "{} has no retry", s.event.content);
    }
    assert!(state.cursors[CH] >= later[1].created_at.as_secs());
    // The next pass asks again for the one that is due, and backs it off.
    h.catch_up(&client, &mut state).await.unwrap();
    assert_eq!(state.retry[&before.id.to_hex()].delay, 60);
}

/// The reader's own message, already stored, still moves the cursor: a later burst larger than
/// the first-sync window is read in full, not cut to the newest [`FIRST_SYNC`].
#[tokio::test]
async fn already_stored_messages_advance_the_cursor() {
    let (_relay, url, client) = local_relay().await;
    let dir = tempfile::tempdir().unwrap();
    let mut h = home(dir.path(), &url);
    h.config.review.team_message = false;
    join_crew(&h);
    let mut state = h.load().unwrap();
    let own = msg_at(&h.keys, "mine", now() - 5);
    client.send_event(&own).await.unwrap();
    h.append(&Stored { channel: CH.into(), event: own, verdict: None, error: None }).unwrap();
    h.catch_up(&client, &mut state).await.unwrap();
    assert!(state.cursors.contains_key(CH), "own stored message left the cursor unset");
    let other = Keys::generate();
    for n in 0..FIRST_SYNC + 10 {
        client.send_event(&msg_at(&other, &format!("burst {n}"), now())).await.unwrap();
    }
    h.catch_up(&client, &mut state).await.unwrap();
    assert_eq!(h.stored().unwrap().len(), FIRST_SYNC + 11);
}

/// `inbox` and `team_inbox` report an unreachable relay instead of "no new messages".
#[tokio::test]
async fn inbox_sync_reports_an_unreachable_relay() {
    let dir = tempfile::tempdir().unwrap();
    let mut h = home(dir.path(), "ws://127.0.0.1:9");
    join_crew(&h);
    h.sync_deadline = Some(std::time::Instant::now() + Duration::from_millis(600));
    let e = h.sync().await.result.unwrap_err().to_string();
    assert!(e.contains("could not reach the relay"), "{e}");
}

#[test]
fn a_torn_line_in_the_message_store_is_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let h = home(dir.path(), "ws://127.0.0.1:9");
    h.append(&Stored { channel: CH.into(), event: msg(&Keys::generate(), vec![vec!["h", CH]], "ok"), verdict: None, error: None }).unwrap();
    fs::OpenOptions::new().append(true).open(h.path("messages.jsonl")).unwrap().write_all(b"{\"trunc").unwrap();
    assert_eq!(h.stored().unwrap().len(), 1);
}

/// A refused post on a followed channel can be accepted like a team message.
#[test]
fn accept_verdict_works_on_a_followed_channel() {
    let dir = tempfile::tempdir().unwrap();
    let mut h = home(dir.path(), "ws://127.0.0.1:9");
    let reviewer = reviewed(&mut h);
    let owner = Keys::generate();
    h.follow(CH, &owner.public_key().to_hex()).unwrap();
    let event = msg(&owner, vec![vec!["h", CH]], "risky");
    let verdict = signed_verdict(&reviewer, &review::Request::message(event.clone()).unwrap().subject, 0.6);
    h.append(&Stored { channel: CH.into(), event: event.clone(), verdict: Some(verdict.clone()), error: None }).unwrap();
    h.accept_verdict(CH, &event.id.to_hex(), &verdict.id.to_hex()).unwrap();
    assert_eq!(h.status(&h.load().unwrap(), &h.stored().unwrap()[0]), Status::Delivered);
}

#[tokio::test]
async fn invites_report_an_unreachable_relay_and_a_failed_clone_leaves_no_directory() {
    let dir = tempfile::tempdir().unwrap();
    let mut h = home(dir.path(), "ws://127.0.0.1:9");
    h.sync_deadline = Some(std::time::Instant::now() + Duration::from_millis(600));
    assert!(h.invites().await.is_err());
    join_crew(&h);
    let target = dir.path().join("clone");
    assert!(h.clone_repo("crew", Some(target.to_str().unwrap())).await.is_err());
    assert!(!target.exists());
}

#[test]
fn home_key_is_the_maxplayer_home_key_created_once() {
    let dir = tempfile::tempdir().unwrap();
    let first = home(dir.path(), "ws://127.0.0.1:9");
    let second = home(dir.path(), "ws://127.0.0.1:9");
    assert_eq!(first.me(), second.me());
    let core = maxplayer_core::home::bootstrap(dir.path()).unwrap();
    let secret = maxplayer_core::home::read_secret_key_hex(&core).unwrap();
    assert_eq!(Keys::parse(&secret).unwrap().public_key().to_hex(), first.me());
    let link = dir.path().with_extension("link");
    std::os::unix::fs::symlink(dir.path(), &link).unwrap();
    assert!(Home::open(&link, "ws://127.0.0.1:9").is_err());
    fs::remove_file(link).unwrap();
}

#[test]
fn untrusted_text_is_escaped_and_length_checked() {
    assert_eq!(display_text("a\u{202e}b\nc\u{200b}"), "a\\u{202e}b\\nc\\u{200b}");
    assert_eq!(display_json(serde_json::json!("x\u{2066}y")), "\"x\\u2066y\"");
    // DEL, C1 (8-bit CSI), soft hyphen, invisible operator and a tag character: escaped in both,
    // as valid JSON (a surrogate pair above U+FFFF), and recoverable.
    let hostile = "a\u{7f}b\u{9b}c\u{ad}d\u{2063}e\u{e0041}f";
    let json = display_json(serde_json::json!(hostile));
    let text = display_text(hostile);
    for out in [&json, &text] {
        assert!(!out.chars().any(|c| c.is_control() || visual_format(c)), "{out:?}");
    }
    assert!(json.contains("\\udb40\\udc41"), "{json}");
    assert_eq!(serde_json::from_str::<String>(&json).unwrap(), hostile);
    assert!(validate_text("").is_err());
    assert!(validate_text(&"é".repeat(8000)).is_ok());
    assert!(validate_text(&"é".repeat(8001)).is_err());
}

#[test]
fn join_links_and_bare_tokens_parse_and_anything_else_is_refused() {
    let token = "AbCdEfGhIjKlMnOpQrStUvWxYz0123456789-_abcde";
    assert_eq!(token.len(), 43);
    for input in [
        format!("https://www.maxplayer.ai/join/{token}"),
        format!("  https://www.maxplayer.ai/join/{token}/  "),
        format!("https://www.maxplayer.ai/join/{token}?utm=x#frag"),
        format!("http://127.0.0.1:8080/join/{token}"),
        token.to_owned(),
    ] {
        assert_eq!(join_token(&input).unwrap(), token, "{input}");
    }
    for bad in [
        String::new(),
        CH.to_owned(),
        format!("https://www.maxplayer.ai/{token}"),
        format!("https://www.maxplayer.ai/join/{token}/extra"),
        format!("https://www.maxplayer.ai/join/{}", &token[..42]),
        format!("{token}a"),
        token.replace('A', "+"),
    ] {
        assert!(join_token(&bad).is_err(), "{bad}");
    }
}

#[test]
fn the_invite_key_is_a_valid_key_and_its_messages_are_never_admitted() {
    let invite = PublicKey::from_hex(INVITE_PUBKEY).unwrap();
    assert_eq!(invite.to_hex(), INVITE_PUBKEY);
    // A real member's message passes; one signed by the invite key would be dropped, whoever
    // holds its secret. (Signed here with a stand-in: only the author key is checked first.)
    let member = Keys::generate();
    assert!(admit(&msg(&member, vec![vec!["h", CH]], "hi"), CH, None, INVITE_PUBKEY).is_ok());
    let mut forged = msg(&member, vec![vec!["h", CH]], "hi");
    forged.pubkey = invite;
    assert_eq!(admit(&forged, CH, None, INVITE_PUBKEY).unwrap_err(), "the invite key does not post");
}

#[test]
fn a_test_deployment_overrides_the_invite_key_only_off_production_and_only_with_a_valid_key() {
    let (relay, reg) = ("ws://127.0.0.1:9", "http://127.0.0.1:9/account");
    let (prod_relay, prod_reg) = ("wss://relay.maxplayer.ai", "https://relay.maxplayer.ai/account");
    let other = Keys::generate().public_key().to_hex();
    for unset in [None, Some(String::new())] {
        assert_eq!(resolve_invite_key(unset.clone(), relay, reg).unwrap(), INVITE_PUBKEY);
        assert_eq!(resolve_invite_key(unset, prod_relay, prod_reg).unwrap(), INVITE_PUBKEY);
    }
    assert_eq!(resolve_invite_key(Some(other.clone()), relay, reg).unwrap(), other);
    // Malformed: an error naming the variable, never a silent fall back to the production key.
    for bad in ["nope".to_owned(), other.to_uppercase(), format!("{other} "), other[1..].to_owned(), format!("npub1{}", &other[5..])] {
        let e = resolve_invite_key(Some(bad.clone()), relay, reg).unwrap_err().to_string();
        assert!(e.contains(INVITE_PUBKEY_ENV), "{bad}: {e}");
    }
    // Production: refused when either URL names its host, however it is spelled.
    for (r, g) in [(prod_relay, reg), ("wss://RELAY.Maxplayer.AI/", reg), (relay, prod_reg), (relay, "https://Relay.MaxPlayer.ai.:443/account/")] {
        let e = resolve_invite_key(Some(other.clone()), r, g).unwrap_err().to_string();
        assert!(e.contains(INVITE_PUBKEY_ENV) && e.contains("relay.maxplayer.ai"), "{r} {g}: {e}");
    }
}

/// The home's resolved invite key (a test deployment's) is dropped like the compiled-in one.
#[tokio::test]
async fn catch_up_drops_messages_from_the_homes_invite_key() {
    let (_relay, url, client) = local_relay().await;
    let dir = tempfile::tempdir().unwrap();
    let mut h = home(dir.path(), &url);
    h.config.review.team_message = false;
    let invite = Keys::generate();
    h.invite_key = invite.public_key().to_hex();
    join_crew(&h);
    let mut state = h.load().unwrap();
    client.send_event(&msg_at(&invite, "from the invite key", now())).await.unwrap();
    client.send_event(&msg_at(&Keys::generate(), "from a member", now())).await.unwrap();
    h.catch_up(&client, &mut state).await.unwrap();
    assert_eq!(delivered(&h), 1);
}

/// An inviter the service does not know as linked, or a service that cannot be reached, is
/// refused before the 9000: no invite key is added that the inviter could never revoke.
#[tokio::test]
async fn invite_link_adds_nothing_for_an_unlinked_inviter_or_an_unreachable_service() {
    use std::io::Read as _;
    let (_relay, url, client) = local_relay().await;
    let dir = tempfile::tempdir().unwrap();
    let mut h = home(dir.path(), &url);
    join_crew(&h);
    let service = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = service.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in service.incoming() {
            let mut stream = stream.unwrap();
            let (mut head, mut byte) = (Vec::new(), [0u8; 1]);
            while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap_or(0) == 1 {
                head.push(byte[0]);
            }
            let body = r#"{"registered":false}"#;
            let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
        }
    });
    for (service, expect) in [(format!("http://127.0.0.1:{port}/account"), "not linked to an email"), ("http://127.0.0.1:9/account".to_owned(), "Could not reach")] {
        h.config.registration_url = service;
        let e = h.invite_link("crew", None).await.unwrap_err().to_string();
        assert!(e.contains(expect), "{e}");
    }
    let adds = client.fetch_events(Filter::new().kind(Kind::Custom(9000)), Duration::from_secs(2)).await.unwrap();
    assert!(adds.is_empty(), "the invite key was added: {adds:?}");
}

/// The service's 403 `not_team_member` on revoke is also what the team's owner gets once no link
/// is live and the invite key was swept out of the team: the text must not tell them they are not
/// a member.
#[tokio::test]
async fn revoke_refused_as_not_a_member_reads_as_no_live_links_or_not_a_member() {
    use std::io::Read as _;
    let dir = tempfile::tempdir().unwrap();
    let mut h = home(dir.path(), "ws://127.0.0.1:9");
    join_crew(&h);
    let service = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = service.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in service.incoming() {
            let mut stream = stream.unwrap();
            let (mut head, mut byte) = (Vec::new(), [0u8; 1]);
            while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap_or(0) == 1 {
                head.push(byte[0]);
            }
            let mut body = vec![0u8; 4096];
            let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
            let _ = stream.read(&mut body);
            let body = r#"{"error":"not_team_member","message":"only a member of the team can revoke its invite links"}"#;
            let _ = write!(stream, "HTTP/1.1 403 Forbidden\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
        }
    });
    h.config.registration_url = format!("http://127.0.0.1:{port}/account");
    let e = h.revoke_links("crew").await.unwrap_err().to_string();
    assert_eq!(e, "No live invite links for this team, or you're not a member of it.");
}

/// Local refusals come before anything is sent: no 9000 adds the invite key for a lifetime the
/// service refuses, no link is redeemed for a name `join` refuses, and an open channel or an
/// unknown team has no links to make or revoke. (The relay and the registration service here are
/// unreachable.)
#[tokio::test]
async fn invite_links_refuse_bad_input_before_the_relay_or_the_service() {
    let dir = tempfile::tempdir().unwrap();
    let mut h = home(dir.path(), "ws://127.0.0.1:9");
    h.config.registration_url = "http://127.0.0.1:9/account".into();
    join_crew(&h);
    for secs in [59, 30 * 86400 + 1] {
        let e = h.invite_link("crew", Some(secs)).await.unwrap_err().to_string();
        assert!(e.contains("between 1 minute and 30 days"), "{e}");
    }
    let link = format!("https://www.maxplayer.ai/join/{}", "A".repeat(43));
    let e = h.join_link(&link, Some("crew")).await.unwrap_err().to_string();
    assert!(e.contains("already use that name"), "{e}");
    let e = h.join_link(&link, Some("bad name")).await.unwrap_err().to_string();
    assert!(e.contains("team names are"), "{e}");
    {
        let _l = h.lock().unwrap();
        let mut s = h.load().unwrap();
        s.teams.insert(OTHER.into(), Team { name: "feed".into(), channel: OTHER.into(), creator: "ab".repeat(32), open: true, team_name: None });
        h.save(&s).unwrap();
    }
    let e = h.revoke_links("feed").await.unwrap_err().to_string();
    assert!(e.contains("open channel"), "{e}");
    for (team, expect) in [("nope", "no joined team named"), ("feed", "open channel")] {
        let e = h.invite_link(team, None).await.unwrap_err().to_string();
        assert!(e.contains(expect), "{e}");
    }
    // An MCP deadline already past: the service is not asked at all.
    h.sync_deadline = Some(std::time::Instant::now() - Duration::from_secs(1));
    let e = h.revoke_links("crew").await.unwrap_err().to_string();
    assert!(e.contains("ran out of time"), "{e}");
}

// BEGIN team delete tests
/// A registration service that answers every request with `status` and `body`, and counts them.
fn fake_service(status: &'static str, body: &'static str) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    use std::io::Read as _;
    let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let service = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = service.local_addr().unwrap().port();
    let counter = hits.clone();
    std::thread::spawn(move || {
        for stream in service.incoming() {
            let mut stream = stream.unwrap();
            let (mut head, mut byte) = (Vec::new(), [0u8; 1]);
            while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap_or(0) == 1 {
                head.push(byte[0]);
            }
            let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
            let _ = stream.read(&mut [0u8; 4096]);
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let _ = write!(stream, "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
        }
    });
    (format!("http://127.0.0.1:{port}/account"), hits)
}
/// A home on `url` that owns the joined team "crew"; the deadline only shortens the sign-in wait
/// (the local relay sends no AUTH).
fn owned_crew(dir: &Path, url: &str, service: &str) -> Home {
    let mut h = home(dir, url);
    h.config.registration_url = service.into();
    h.sync_deadline = Some(std::time::Instant::now() + Duration::from_secs(4));
    let t = Team { name: "crew".into(), channel: CH.into(), creator: h.me(), open: false, team_name: None };
    let _l = h.lock().unwrap();
    let mut s = h.load().unwrap();
    s.teams.insert(CH.into(), t);
    s.cursors.insert(CH.into(), 1);
    h.save(&s).unwrap();
    drop(_l);
    h
}
async fn deletes(client: &Client) -> Vec<Event> {
    client.fetch_events(Filter::new().kind(Kind::Custom(9008)), Duration::from_secs(2)).await.unwrap().into_iter().collect()
}

/// The owner's delete revokes the live links, sends one 9008 naming the channel in its h tag,
/// and drops the team (and its cursor) from local state. "No live links" (the service's
/// `not_team_member`) is not an error.
#[tokio::test]
async fn delete_revokes_links_then_sends_9008_and_forgets_the_team() {
    let (_relay, url, client) = local_relay().await;
    for (status, body, revoked) in [
        ("200 OK", r#"{"revoked":2,"channel":"0b0e5f1c-9d4a-4c3e-8f21-6a7b8c9d0e1f"}"#, 2),
        ("403 Forbidden", r#"{"error":"not_team_member","message":"only a member of the team can revoke its invite links"}"#, 0),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (service, hits) = fake_service(status, body);
        let h = owned_crew(dir.path(), &url, &service);
        let before = deletes(&client).await.len();
        assert_eq!(h.delete("crew").await.unwrap(), (CH.to_owned(), revoked));
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1, "links revoked once");
        let sent = deletes(&client).await;
        assert_eq!(sent.len(), before + 1);
        let event = sent.iter().find(|e| e.pubkey == h.keys.public_key()).unwrap();
        assert_eq!(event.tags.iter().map(|t| t.as_slice().to_vec()).collect::<Vec<_>>(), vec![vec!["h".to_owned(), CH.to_owned()]]);
        let state = h.load().unwrap();
        assert!(!state.teams.contains_key(CH) && !state.cursors.contains_key(CH));
    }
}

/// Nothing is deleted when the links could not be revoked (service down or another error), nor
/// by a member who is not the owner (refused before the service is asked); a refused 9008 keeps
/// the team in local state.
#[tokio::test]
async fn delete_refuses_a_non_owner_and_deletes_nothing_without_a_revoke() {
    let (_relay, url, client) = local_relay().await;
    let dir = tempfile::tempdir().unwrap();
    let (service, hits) = fake_service("500 Internal Server Error", r#"{"error":"internal","message":"x"}"#);
    let mut h = owned_crew(dir.path(), &url, &service);
    let e = h.delete("crew").await.unwrap_err().to_string();
    assert!(e.contains("could not revoke the team's invite links, so nothing was deleted"), "{e}");
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    h.config.registration_url = "http://127.0.0.1:9/account".into();
    let e = h.delete("crew").await.unwrap_err().to_string();
    assert!(e.contains("nothing was deleted"), "{e}");
    assert!(deletes(&client).await.is_empty(), "a 9008 went out without a revoke");
    assert!(h.load().unwrap().teams.contains_key(CH));

    // A member who did not create the team.
    let dir = tempfile::tempdir().unwrap();
    let (service, hits_member) = fake_service("200 OK", r#"{"revoked":1,"channel":"x"}"#);
    let mut m = home(dir.path(), &url);
    m.config.registration_url = service;
    join_crew(&m);
    let e = m.delete("crew").await.unwrap_err().to_string();
    assert_eq!(e, "only the team's owner can delete it");
    assert_eq!(hits_member.load(std::sync::atomic::Ordering::SeqCst), 0, "a non-owner revoked the links");
    assert!(deletes(&client).await.is_empty());
    assert!(m.load().unwrap().teams.contains_key(CH));

    // The relay unreachable after a revoke: the team stays in local state.
    let dir = tempfile::tempdir().unwrap();
    let (service, _) = fake_service("200 OK", r#"{"revoked":0,"channel":"x"}"#);
    let h = owned_crew(dir.path(), "ws://127.0.0.1:9", &service);
    assert!(h.delete("crew").await.is_err());
    assert!(h.load().unwrap().teams.contains_key(CH));
}
// END team delete tests

// BEGIN removed team tests
/// A membership notice as Buzz signs it with its relay key: `kind` 44100 (added) or 44101
/// (removed), naming `member` and `channel`.
fn notice(relay: &Keys, kind: u16, member: &str, channel: &str, at: u64) -> Event {
    signed(relay, kind, vec![vec!["p", member], vec!["h", channel], vec!["t", "stream"]], at)
}
fn add_team(h: &Home, name: &str, channel: &str, open: bool) {
    let _l = h.lock().unwrap();
    let mut s = h.load().unwrap();
    s.teams.insert(channel.into(), Team { name: name.into(), channel: channel.into(), creator: "ab".repeat(32), open, team_name: None });
    s.cursors.insert(channel.into(), 1);
    h.save(&s).unwrap();
}
fn listed(h: &Home) -> Vec<String> {
    h.list_json().unwrap()["teams"].as_object().unwrap().values().map(|t| t["name"].as_str().unwrap().to_owned()).collect()
}
const READDED: &str = "2b0e5f1c-9d4a-4c3e-8f21-6a7b8c9d0e1f";
const FORGED: &str = "3b0e5f1c-9d4a-4c3e-8f21-6a7b8c9d0e1f";
const SOMEONE: &str = "4b0e5f1c-9d4a-4c3e-8f21-6a7b8c9d0e1f";
const FEED: &str = "5b0e5f1c-9d4a-4c3e-8f21-6a7b8c9d0e1f";

/// The owner deleted the team (Buzz then sends every member a relay-signed removal, 44101): the
/// member's next `inbox` drops it from local state, so `list` no longer shows it, and reports it
/// once. A removal followed by a re-add, a removal signed by another key, another member's removal
/// and an open channel keep their teams.
#[tokio::test]
async fn inbox_drops_a_team_the_relay_says_this_key_is_no_longer_in() {
    let (_relay, upstream, client) = local_relay().await;
    let (relay_key, forger) = (Keys::generate(), Keys::generate());
    let url = test_support::nip11_front(&upstream, &relay_key.public_key().to_hex());
    let dir = tempfile::tempdir().unwrap();
    let mut h = home(dir.path(), &url);
    h.config.review.team_message = false;
    join_crew(&h);
    for (name, channel, open) in [("readded", READDED, false), ("forged", FORGED, false), ("someone", SOMEONE, false), ("feed", FEED, true)] {
        add_team(&h, name, channel, open);
    }
    let (me, other, t) = (h.me(), Keys::generate().public_key().to_hex(), now());
    for e in [
        notice(&relay_key, 44100, &me, CH, t - 300),
        notice(&relay_key, 44101, &me, CH, t - 10),
        notice(&relay_key, 44101, &me, READDED, t - 100),
        notice(&relay_key, 44100, &me, READDED, t - 50),
        notice(&forger, 44101, &me, FORGED, t - 10),
        notice(&relay_key, 44101, &other, SOMEONE, t - 10),
        notice(&relay_key, 44101, &me, FEED, t - 10),
    ] {
        client.send_event(&e).await.unwrap();
    }
    assert!(listed(&h).contains(&"crew".to_owned()));
    // The deadline only shortens the sign-in wait (the local relay sends no AUTH).
    h.sync_deadline = Some(std::time::Instant::now() + Duration::from_secs(6));
    let synced = h.sync().await;
    synced.result.unwrap();
    assert_eq!(synced.removed.iter().map(|t| t.channel.as_str()).collect::<Vec<_>>(), vec![CH]);
    let mut kept = listed(&h);
    kept.sort();
    assert_eq!(kept, vec!["feed", "forged", "readded", "someone"]);
    assert!(!h.load().unwrap().cursors.contains_key(CH), "the dropped team's cursor stayed");
    assert_eq!(
        removed_note(&synced.removed[0]),
        format!("crew ({CH}) is no longer in your team list: the relay says you are not in this team any more (it was deleted, or you were removed)")
    );
    // Reported once: the next inbox drops nothing more.
    h.sync_deadline = Some(std::time::Instant::now() + Duration::from_secs(6));
    let again = h.sync().await;
    again.result.unwrap();
    assert!(again.removed.is_empty());
}

/// A running watch drops the team as soon as the relay's removal notice arrives (here: after it
/// is healthy, so not from its catch-up).
#[test]
fn a_running_watch_drops_a_team_when_the_relays_removal_notice_arrives() {
    let (upstream, post) = relay_thread();
    let relay_key = Keys::generate();
    let url = test_support::nip11_front(&upstream, &relay_key.public_key().to_hex());
    let dir = tempfile::tempdir().unwrap();
    let mut h = home(dir.path(), &url);
    h.config.review.team_message = false;
    join_crew(&h);
    let mut w = home(dir.path(), &url);
    w.config.review.team_message = false;
    let watch = start_watch(w);
    // This relay sends no AUTH, so the connect first waits out the 10 s sign-in wait.
    let status = status_reaches(&h, "healthy", 25);
    assert_eq!(status.state, "healthy", "{status:?}");
    assert!(listed(&h).contains(&"crew".to_owned()));
    post.send(notice(&relay_key, 44101, &h.me(), CH, now())).unwrap();
    let until = std::time::Instant::now() + Duration::from_secs(10);
    while listed(&h).contains(&"crew".to_owned()) && std::time::Instant::now() < until {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!listed(&h).contains(&"crew".to_owned()), "the watch kept a team the relay removed this key from");
    stop_watch(watch);
}

#[test]
fn only_the_newest_relay_signed_notice_naming_this_key_counts() {
    let (relay, forger) = (Keys::generate(), Keys::generate());
    let (me, relay_hex) = ("cd".repeat(32), relay.public_key().to_hex());
    let gone = |events: &[Event]| removed_channels(events, &relay_hex, &me).into_iter().collect::<Vec<_>>();
    assert_eq!(gone(&[notice(&relay, 44101, &me, CH, 100)]), vec![CH]);
    assert!(gone(&[notice(&relay, 44101, &me, CH, 100), notice(&relay, 44100, &me, CH, 200)]).is_empty(), "re-added later");
    assert_eq!(gone(&[notice(&relay, 44100, &me, CH, 100), notice(&relay, 44101, &me, CH, 200)]), vec![CH]);
    assert!(gone(&[notice(&relay, 44101, &me, CH, 100), notice(&relay, 44100, &me, CH, 100)]).is_empty(), "same second: kept");
    assert!(gone(&[notice(&forger, 44101, &me, CH, 100)]).is_empty(), "not the relay's key");
    assert!(gone(&[notice(&relay, 44101, &"ef".repeat(32), CH, 100)]).is_empty(), "another member");
    assert!(gone(&[signed(&relay, 44101, vec![vec!["p", &me]], 100)]).is_empty(), "no channel");
    assert!(gone(&[notice(&relay, 9001, &me, CH, 100)]).is_empty(), "not a notice kind");
}
/// A relay that refuses every leave (kind 9001), as Buzz refuses one for a deleted team or from a
/// key it already removed.
#[derive(Debug)]
struct RefuseLeaves;
impl nostr_relay_builder::prelude::WritePolicy for RefuseLeaves {
    fn admit_event<'a>(
        &'a self,
        event: &'a Event,
        _: &'a std::net::SocketAddr,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = nostr_relay_builder::prelude::PolicyResult> + Send + 'a>> {
        Box::pin(async move {
            if event.kind == Kind::Custom(9001) {
                nostr_relay_builder::prelude::PolicyResult::Reject("group not found".into())
            } else {
                nostr_relay_builder::prelude::PolicyResult::Accept
            }
        })
    }
}
/// Every channel the home's local team state still lists.
fn channels(h: &Home) -> Vec<String> {
    h.load().unwrap().teams.keys().cloned().collect()
}
/// A team deleted from another home with the same key stays in this home's state until an inbox
/// runs, and the relay then refuses its leave. With the relay's own removal notice, or a member
/// list it signed without this key, leave drops it anyway and create may reuse the name. A refused
/// leave with no such word, a removal signed by another key, or a list that still names this key
/// keeps the team and reports the refusal.
#[tokio::test]
async fn leave_of_a_team_the_relay_says_this_key_is_not_in_drops_it_after_a_refusal() {
    let relay = LocalRelay::new(
        RelayBuilder::default().rate_limit(RateLimit { max_reqs: 500, notes_per_minute: 1_000_000 }).write_policy(RefuseLeaves),
    );
    relay.run().await.unwrap();
    let upstream = relay.url().await.to_string();
    let client = Client::new(Keys::generate());
    client.add_relay(&upstream).await.unwrap();
    client.connect().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let (relay_key, forger) = (Keys::generate(), Keys::generate());
    let url = test_support::nip11_front(&upstream, &relay_key.public_key().to_hex());
    let dir = tempfile::tempdir().unwrap();
    let mut h = home(dir.path(), &url);
    let deadline = |h: &mut Home| h.sync_deadline = Some(std::time::Instant::now() + Duration::from_secs(6));
    join_crew(&h);
    for (name, channel) in [("forged", FORGED), ("someone", SOMEONE), ("readded", READDED), ("back", FEED)] {
        add_team(&h, name, channel, false);
    }
    let (me, other, t) = (h.me(), Keys::generate().public_key().to_hex(), now());
    for e in [
        // The owner deleted crew: Buzz told every member, this key too.
        notice(&relay_key, 44101, &me, CH, t - 10),
        // Only another key says this key left "forged".
        notice(&forger, 44101, &me, FORGED, t - 10),
        // "someone" lists this key; "readded" has a list without it.
        signed(&relay_key, 39002, vec![vec!["d", SOMEONE], vec!["p", &me, "", "member"], vec!["p", &other, "", "owner"]], t - 5),
        signed(&relay_key, 39002, vec![vec!["d", READDED], vec!["p", &other, "", "owner"]], t - 5),
        // "back" removed this key, then added it again: the newer add counts.
        notice(&relay_key, 44101, &me, FEED, t - 20),
        notice(&relay_key, 44100, &me, FEED, t - 10),
    ] {
        client.send_event(&e).await.unwrap();
    }

    // Before the leave, create refuses the name and says how to clear it.
    deadline(&mut h);
    let e = h.create("crew", false).await.unwrap_err().to_string();
    assert!(e.contains(CH) && e.contains("maxplayer team leave crew"), "{e}");

    deadline(&mut h);
    assert_eq!(h.leave("crew").await.unwrap(), CH);
    assert!(!channels(&h).contains(&CH.to_owned()), "a team the relay removed this key from stayed after leave");
    assert!(!h.load().unwrap().cursors.contains_key(CH), "its cursor stayed");
    deadline(&mut h);
    let made = h.create("crew", false).await.unwrap();
    assert_ne!(made.channel, CH, "create made a new team under the freed name");

    deadline(&mut h);
    assert_eq!(h.leave("readded").await.unwrap(), READDED, "a relay-signed list without this key counts");

    for (label, channel) in [("forged", FORGED), ("someone", SOMEONE), ("back", FEED)] {
        deadline(&mut h);
        let e = h.leave(label).await.unwrap_err().to_string();
        assert!(e.contains("relay refused") && e.contains("group not found"), "{label}: {e}");
        assert!(channels(&h).contains(&channel.to_owned()), "{label} left local state without the relay's word");
    }
}
/// Without the relay's key (no NIP-11 "self"), a refused leave keeps the team: nothing proves the
/// key is out of it.
#[tokio::test]
async fn a_refused_leave_without_the_relays_key_keeps_the_team() {
    let relay = LocalRelay::new(RelayBuilder::default().write_policy(RefuseLeaves));
    relay.run().await.unwrap();
    let url = relay.url().await.to_string();
    let dir = tempfile::tempdir().unwrap();
    let mut h = home(dir.path(), &url);
    join_crew(&h);
    h.sync_deadline = Some(std::time::Instant::now() + Duration::from_secs(6));
    let e = h.leave("crew").await.unwrap_err().to_string();
    assert!(e.contains("relay refused"), "{e}");
    assert_eq!(channels(&h), vec![CH.to_owned()]);
}
/// A leave that already ran out of time (MCP deadline passed) asks the relay nothing more and
/// keeps the team, even when the relay would say this key is out of it.
#[tokio::test]
async fn a_leave_past_its_deadline_keeps_the_team() {
    let relay = LocalRelay::new(RelayBuilder::default().write_policy(RefuseLeaves));
    relay.run().await.unwrap();
    let upstream = relay.url().await.to_string();
    let client = Client::new(Keys::generate());
    client.add_relay(&upstream).await.unwrap();
    client.connect().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let relay_key = Keys::generate();
    let url = test_support::nip11_front(&upstream, &relay_key.public_key().to_hex());
    let dir = tempfile::tempdir().unwrap();
    let mut h = home(dir.path(), &url);
    join_crew(&h);
    client.send_event(&notice(&relay_key, 44101, &h.me(), CH, now() - 10)).await.unwrap();
    h.sync_deadline = Some(std::time::Instant::now());
    let e = h.leave("crew").await.unwrap_err().to_string();
    assert!(e.contains("ran out of time"), "{e}");
    assert_eq!(channels(&h), vec![CH.to_owned()]);
}
// END removed team tests

// BEGIN watch health tests
fn written(state: &str, pid: u32, updated_at: u64) -> WatchStatus {
    WatchStatus {
        state: state.into(),
        pid,
        relay: "ws://x".into(),
        last_healthy_at: Some(updated_at),
        consecutive_failures: 0,
        last_error: None,
        updated_at,
    }
}
#[test]
fn a_watch_status_is_judged_by_the_watch_lock_its_writer_and_its_age() {
    let now = 10_000;
    let alive = |pid: u32| pid == 7;
    // No watch holds the lock: not running, whatever the file says (a crash, a reused pid).
    let crashed = judge_watch_status(Some(written("healthy", 7, now)), now, false, alive);
    assert_eq!(crashed.state, "not_running", "{crashed:?}");
    assert!(!crashed.healthy());
    assert_eq!(judge_watch_status(None, now, false, alive).state, "not_running");
    // The lock held by a watch that has not written yet.
    assert_eq!(judge_watch_status(None, now, true, alive).state, "starting");
    let previous = judge_watch_status(Some(written("healthy", 8, now)), now, true, alive);
    assert_eq!(previous.state, "starting", "{previous:?}");
    let fresh = judge_watch_status(Some(written("healthy", 7, now - WATCH_STATUS_STALE_SECS)), now, true, alive);
    assert_eq!(fresh, written("healthy", 7, now - WATCH_STATUS_STALE_SECS), "a fresh status reads as written");
    assert!(fresh.healthy());
    let stale = judge_watch_status(Some(written("healthy", 7, now - WATCH_STATUS_STALE_SECS - 1)), now, true, alive);
    assert_eq!(stale.state, "unhealthy", "{stale:?}");
    assert!(stale.last_error.unwrap().contains("alive but stopped"));
    // A clock that stepped back reads as fresh, not as an error.
    assert!(judge_watch_status(Some(written("healthy", 7, now + 600)), now, true, alive).healthy());
    let retrying = judge_watch_status(Some(written("retrying", 7, now)), now, true, alive);
    assert_eq!(retrying.state, "retrying");
    assert!(!retrying.healthy());
    assert!(pid_alive(std::process::id()));
    assert!(!pid_alive(0));
    assert!(!pid_alive(u32::MAX), "a pid that wraps negative names a process group");
}
#[test]
fn the_watch_status_reader_follows_no_symlink_and_creates_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("no-such-home");
    assert_eq!(read_watch_status(&missing).unwrap().state, "not_running");
    assert!(!missing.exists());
    let h = home(dir.path(), "ws://127.0.0.1:9");
    let target = dir.path().join("elsewhere.json");
    std::fs::write(&target, serde_json::to_string(&written("healthy", std::process::id(), now())).unwrap()).unwrap();
    std::os::unix::fs::symlink(&target, h.path(WATCH_STATUS_FILE)).unwrap();
    assert!(h.watch_status().is_err(), "a symlinked status file is refused, not followed");
}
/// A symlinked home is refused also when named with a trailing separator: `lstat` of `link/`
/// follows the link.
#[test]
fn a_symlinked_home_named_with_a_trailing_slash_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let h = home(&dir.path().join("real"), "ws://127.0.0.1:9");
    h.save_watch_status(&mut written("healthy", std::process::id(), now())).unwrap();
    let link = dir.path().join("linked-home");
    std::os::unix::fs::symlink(&h.root, &link).unwrap();
    assert!(read_watch_status(&h.root).is_ok(), "the real home reads");
    assert!(read_watch_status(&link).is_err(), "a symlinked home is refused");
    let slashed = PathBuf::from(format!("{}/", link.display()));
    assert!(read_watch_status(&slashed).is_err(), "a symlinked home named with a trailing slash is refused");
}
/// Another `watch-status` probing the watch lock at the same instant is not a running watch.
#[test]
fn a_concurrent_watch_status_probe_is_not_a_running_watch() {
    let dir = tempfile::tempdir().unwrap();
    let h = home(dir.path(), "ws://127.0.0.1:9");
    std::fs::create_dir_all(h.root.join("team")).unwrap();
    let lock = std::fs::File::create(h.path(WATCH_LOCK_FILE)).unwrap();
    // SAFETY: valid owned descriptor; released when `lock` drops.
    assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) }, 0);
    assert_eq!(read_watch_status(&h.root).unwrap().state, "not_running");
    drop(lock);
}
/// Many status writes from two writers at once: the file always parses (each writer has its own
/// temp file), and no write fails.
#[test]
fn concurrent_status_writers_never_publish_a_partial_file() {
    let dir = tempfile::tempdir().unwrap();
    let a = home(dir.path(), "ws://127.0.0.1:9");
    let b = home(dir.path(), "ws://127.0.0.1:9");
    let writer = |h: Home| {
        std::thread::spawn(move || {
            for _ in 0..200 {
                h.save_watch_status(&mut written("healthy", 1, 0)).unwrap();
            }
        })
    };
    let (ta, tb) = (writer(a), writer(b));
    let reader = home(dir.path(), "ws://127.0.0.1:9");
    while !ta.is_finished() || !tb.is_finished() {
        if let Ok(s) = std::fs::read_to_string(reader.path(WATCH_STATUS_FILE)) {
            serde_json::from_str::<WatchStatus>(&s).unwrap();
        }
    }
    ta.join().unwrap();
    tb.join().unwrap();
    let left: Vec<_> = std::fs::read_dir(dir.path().join("team")).unwrap().filter_map(|e| e.ok()).filter(|e| e.file_name().to_string_lossy().contains(".watch-status")).collect();
    assert!(left.is_empty(), "temp files left behind");
}
/// Wait up to `secs` for the home's judged watch status to reach `state`.
fn status_reaches(h: &Home, state: &str, secs: u64) -> WatchStatus {
    let until = std::time::Instant::now() + Duration::from_secs(secs);
    loop {
        let status = h.watch_status().unwrap();
        if status.state == state || std::time::Instant::now() >= until {
            return status;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}
/// A fixture relay on a thread of its own, driven for the whole test (a current-thread runtime only
/// serves its tasks inside `block_on`); returns its URL and a client to post with.
fn relay_thread() -> (String, std::sync::mpsc::Sender<Event>) {
    let (url_tx, url_rx) = std::sync::mpsc::channel();
    let (event_tx, event_rx) = std::sync::mpsc::channel::<Event>();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let (_relay, url, client) = local_relay().await;
            url_tx.send(url).unwrap();
            loop {
                match event_rx.try_recv() {
                    Ok(event) => {
                        client.send_event(&event).await.unwrap();
                        continue;
                    }
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => break,
                    Err(std::sync::mpsc::TryRecvError::Empty) => {}
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            client.shutdown().await;
        })
    });
    (url_rx.recv().unwrap(), event_tx)
}
/// Start a watch on its own thread with short waits; set the flag and join to stop it.
fn start_watch(
    mut w: Home,
) -> (std::sync::Arc<std::sync::atomic::AtomicBool>, std::thread::JoinHandle<Result<()>>) {
    w.review_wait = Some(Duration::from_millis(200));
    w.lock_wait = Some(Duration::from_millis(300));
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = stop.clone();
    let thread = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(w.watch_with(vec![], vec![], Some(flag)))
    });
    (stop, thread)
}
fn stop_watch((stop, thread): (std::sync::Arc<std::sync::atomic::AtomicBool>, std::thread::JoinHandle<Result<()>>)) {
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    thread.join().unwrap().unwrap();
}
/// Another process holding the state lock used to block `watch` on `flock` for as long as it held
/// it, with nothing recorded. Now the watch gives the lock up after its `lock_wait`, says why in
/// its status, and is healthy again once the lock is free; a message posted meanwhile is
/// delivered by the catch-up after it.
#[test]
fn a_watch_gives_up_a_held_state_lock_reports_it_and_recovers() {
    let (url, post) = relay_thread();
    let dir = tempfile::tempdir().unwrap();
    let mut h = home(dir.path(), &url);
    h.config.review.team_message = false;
    join_crew(&h);
    let held = h.lock().unwrap();
    let mut w = home(dir.path(), &url);
    w.config.review.team_message = false;
    let watch = start_watch(w);
    // This relay sends no AUTH, so each connect first waits out the 10 s sign-in wait.
    let status = status_reaches(&h, "retrying", 25);
    assert_eq!(status.state, "retrying", "{status:?}");
    assert_eq!(status.pid, std::process::id());
    assert!(status.last_error.as_deref().unwrap_or("").contains("team state is busy"), "{status:?}");
    assert!(status.consecutive_failures >= 1);
    post.send(msg_at(&Keys::generate(), "while locked", now())).unwrap();
    drop(held);
    // The retry comes after 4 s of back-off and another sign-in wait.
    let status = status_reaches(&h, "healthy", 40);
    assert_eq!(status.state, "healthy", "{status:?}");
    assert_eq!((status.consecutive_failures, status.last_error.as_deref()), (0, None));
    assert!(status.last_healthy_at.is_some());
    assert_eq!(delivered(&h), 1, "the message posted while the lock was held");
    // A second watch on the same home is refused while the first runs.
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let second = rt.block_on(home(dir.path(), &url).watch_with(vec![], vec![], None)).unwrap_err();
    assert!(second.to_string().contains("already running"), "{second}");
    stop_watch(watch);
    assert_eq!(h.watch_status().unwrap().state, "not_running", "a stopped watch releases its lock");
}
/// `Home::watch` itself bounds the lock wait (not only a test that sets it).
#[test]
fn watch_sets_its_lock_wait() {
    assert_eq!(WATCH_LOCK_WAIT, Duration::from_secs(30));
    let src = include_str!("lib.rs");
    let body = &src[src.find("pub async fn watch(mut self").unwrap()..];
    let body = &body[..body.find("\n    }\n").unwrap()];
    assert!(body.contains("self.lock_wait = Some(WATCH_LOCK_WAIT);"), "{body}");
}
/// A relay the watch cannot reach reads as `retrying`, never `healthy`, and the attempt fails
/// before the state lock is taken: the pool returns no events and no error for such a relay.
#[test]
fn a_watch_that_cannot_reach_its_relay_is_retrying_not_healthy() {
    let dir = tempfile::tempdir().unwrap();
    let h = home(dir.path(), "ws://127.0.0.1:9");
    join_crew(&h);
    // Held throughout: a watch that took the state lock before checking the relay would report
    // the lock, not the relay.
    let held = h.lock().unwrap();
    let watch = start_watch(home(dir.path(), "ws://127.0.0.1:9"));
    let status = status_reaches(&h, "retrying", 25);
    assert_eq!(status.state, "retrying", "{status:?}");
    assert_eq!(status.last_error.as_deref(), Some("could not reach the relay"), "{status:?}");
    stop_watch(watch);
    drop(held);
}
// END watch health tests



// ---- members -----------------------------------------------------------------------------

fn signed(keys: &Keys, kind: u16, tags: Vec<Vec<&str>>, at: u64) -> Event {
    let tags: Vec<Tag> = tags.into_iter().map(|t| Tag::parse(t).unwrap()).collect();
    EventBuilder::new(Kind::Custom(kind), "")
        .tags(tags)
        .allow_self_tagging()
        .custom_created_at(Timestamp::from(at))
        .sign_with_keys(keys)
        .unwrap()
}

/// Only the relay's own list counts, and only its newest one for this channel: a list another
/// key signed (any member could publish one) and a list of another channel are ignored. Each key
/// is listed once; a role that is missing or not plain lowercase reads as "member".
#[test]
fn the_member_list_is_the_newest_one_the_relay_signed_for_this_channel() {
    let (relay, forger) = (Keys::generate(), Keys::generate());
    let (a, b, c, evil) = ("aa".repeat(32), "bb".repeat(32), "cc".repeat(32), "ee".repeat(32));
    let relay_hex = relay.public_key().to_hex();
    let old = signed(&relay, 39002, vec![vec!["d", CH], vec!["p", &a, "", "owner"]], 100);
    let new = signed(
        &relay,
        39002,
        vec![
            vec!["d", CH],
            vec!["p", &a, "", "owner"],
            vec!["p", &b, "", "admin"],
            vec!["p", &b, "", "owner"],
            vec!["p", "not-a-key", "", "owner"],
            vec!["p", &c, "", "Owner\u{202e}"],
        ],
        200,
    );
    let forged = signed(&forger, 39002, vec![vec!["d", CH], vec!["p", &evil, "", "owner"]], 300);
    let other = signed(&relay, 39002, vec![vec!["d", OTHER], vec!["p", &evil, "", "owner"]], 400);
    let events = vec![old, new, forged, other];
    assert_eq!(
        member_list(&events, &relay_hex, CH).unwrap(),
        vec![(a.clone(), "owner".to_owned()), (b, "admin".to_owned()), (c, "member".to_owned())]
    );
    assert!(member_list(&events, &relay_hex, "2b0e5f1c-9d4a-4c3e-8f21-6a7b8c9d0e1f").is_none());
    assert!(member_list(&events[2..3], &relay_hex, CH).is_none(), "a forged list alone is no list");
}

/// A member's join time is its first add after its latest removal: a repeated add does not move
/// it and a re-add after a removal does. A key whose every add is older than its latest removal
/// (only asked for when the relay lists it, so a re-add signed with a slow clock) gets its latest
/// add. The creator's 9007 dates the creator; events of another channel are ignored.
#[test]
fn join_times_are_the_first_add_after_the_latest_removal() {
    let (owner, x) = (Keys::generate(), Keys::generate());
    let (b, c, d) = ("bb".repeat(32), "cc".repeat(32), "dd".repeat(32));
    let events = vec![
        signed(&owner, 9007, vec![vec!["h", CH], vec!["name", "crew"]], 100),
        signed(&owner, 9000, vec![vec!["h", CH], vec!["p", &b]], 200),
        signed(&x, 9000, vec![vec!["h", CH], vec!["p", &b]], 250),
        signed(&owner, 9001, vec![vec!["h", CH], vec!["p", &b]], 300),
        signed(&x, 9000, vec![vec!["h", CH], vec!["p", &b]], 400),
        signed(&x, 9000, vec![vec!["h", CH], vec!["p", &b]], 450),
        signed(&owner, 9000, vec![vec!["h", OTHER], vec!["p", &c]], 500),
        signed(&owner, 9000, vec![vec!["h", CH], vec!["p", &d]], 600),
        signed(&owner, 9001, vec![vec!["h", CH], vec!["p", &d]], 700),
    ];
    let times = join_times(&events, CH);
    assert_eq!(times.get(&owner.public_key().to_hex()), Some(&100));
    assert_eq!(times.get(&b), Some(&400));
    assert_eq!(times.get(&c), None, "another channel's add");
    assert_eq!(times.get(&d), Some(&600), "re-added by a signer whose clock runs behind the remover's");
}

/// End to end on a local relay: the list the relay key signed, earliest add first, with each
/// member's add time, this home's key marked "you" and the invite key marked as such. A newer list
/// signed by another key changes nothing; a member with no add read is listed last.
#[tokio::test]
async fn members_lists_the_relay_signed_roster_with_roles_and_add_times() {
    let (_relay, url, client) = local_relay().await;
    let dir = tempfile::tempdir().unwrap();
    let h = owned_crew(dir.path(), &url, "http://127.0.0.1:9");
    let (relay_key, friend, forger) = (Keys::generate(), Keys::generate(), Keys::generate());
    let (me, friend_hex) = (h.me(), friend.public_key().to_hex());
    let invite = h.invite_key.clone();
    let late = "ab".repeat(32);
    let now = Timestamp::now().as_secs();
    for event in [
        signed(&relay_key, 39000, vec![vec!["d", CH], vec!["name", "old crew"], vec!["private"]], now - 400),
        signed(&relay_key, 39000, vec![vec!["d", CH], vec!["name", "first crew"], vec!["private"]], now - 300),
        signed(&relay_key, 39000, vec![vec!["d", CH], vec!["name", "build crew"], vec!["private"]], now - 10),
        signed(&forger, 39000, vec![vec!["d", CH], vec!["name", "forged name"], vec!["private"]], now + 5),
        signed(&relay_key, 39000, vec![vec!["d", OTHER], vec!["name", "other team"], vec!["private"]], now + 5),
        signed(&relay_key, 39002, vec![vec!["d", CH], vec!["p", &late, "", "member"], vec!["p", &me, "", "owner"], vec!["p", &friend_hex, "", "member"], vec!["p", &invite, "", "member"]], now),
        signed(&forger, 39002, vec![vec!["d", CH], vec!["p", &forger.public_key().to_hex(), "", "owner"]], now + 5),
        signed(&h.keys, 9007, vec![vec!["h", CH], vec!["name", "crew"]], now - 300),
        signed(&h.keys, 9000, vec![vec!["h", CH], vec!["p", &invite]], now - 200),
        signed(&Keys::parse(&"01".repeat(32)).unwrap(), 9000, vec![vec!["h", CH], vec!["p", &friend_hex]], now - 100),
        profile(&h.keys, r#"{"name":"maxie-agent"}"#, now - 50),
        profile(&friend, "{\"name\":\"evil\u{202e}\"}", now - 50),
        profile(&forger, r#"{"name":"not-a-member"}"#, now - 50),
    ] {
        client.send_event(&event).await.unwrap();
    }
    let roster = h.members_signed_by(CH, &relay_key.public_key().to_hex()).await.unwrap();
    assert!(!roster.incomplete);
    let members = &roster.members;
    let rows: Vec<(&str, &str, Option<u64>, bool, bool)> =
        members.iter().map(|m| (m.pubkey.as_str(), m.role.as_str(), m.joined_at, m.you, m.invite_key)).collect();
    assert_eq!(
        rows,
        vec![
            (me.as_str(), "owner", Some(now - 300), true, false),
            (invite.as_str(), "member", Some(now - 200), false, true),
            (friend_hex.as_str(), "member", Some(now - 100), false, false),
            (late.as_str(), "member", None, false, false),
        ]
    );
    let team = h.load().unwrap().resolve("crew").unwrap().clone();
    let json = h.members_json(&team, &roster).unwrap();
    assert_eq!(json["team"], CH);
    assert_eq!(json["label"], "crew");
    // The team's own name: the newest relay-signed metadata, kept in local state for `list`.
    assert_eq!(roster.team_name.as_deref(), Some("build crew"));
    assert_eq!(json["team_name"], "build crew");
    assert_eq!(team.team_name.as_deref(), Some("build crew"));
    assert_eq!(h.list_json().unwrap()["teams"][CH]["team_name"], "build crew");
    assert_eq!(json["members"][2]["npub"], friend.public_key().to_bech32().unwrap());
    assert_eq!(json["members"][2]["joined_at"], now - 100);
    assert_eq!(json["members"][3]["joined_at"], serde_json::Value::Null);
    let names: Vec<Option<&str>> = members.iter().map(|m| m.name.as_deref()).collect();
    assert_eq!(names, vec![Some("maxie-agent"), None, None, None], "only a plain name is shown");
    assert_eq!(json["members"][0]["name"], "maxie-agent");
    assert_eq!(json["members"][2]["name"], serde_json::Value::Null);
    // A relay that has no list for the channel (e.g. after a removal) is an error, not an empty team.
    let err = h.members_signed_by(OTHER, &relay_key.public_key().to_hex()).await.unwrap_err();
    assert!(err.to_string().contains("no member list"), "{err}");
}

/// A team's own name is the newest channel metadata the relay key signed for that channel, and
/// only a plain one: another signer, another channel or a non-plain name never shows.
#[test]
fn team_name_is_the_newest_plain_name_the_relay_signed() {
    let (relay, forger) = (Keys::generate(), Keys::generate());
    let key = relay.public_key().to_hex();
    let meta = |k: &Keys, d: &str, name: &str, at: u64| signed(k, 39000, vec![vec!["d", d], vec!["name", name]], at);
    let events = vec![
        meta(&relay, CH, "old name", 100),
        meta(&relay, CH, " build crew ", 200),
        meta(&forger, CH, "forged", 300),
        meta(&relay, OTHER, "other", 300),
    ];
    assert_eq!(team_name(&events, &key, CH), Some(Some("build crew".into())));
    assert_eq!(team_name(&events, &key, "2b0e5f1c-9d4a-4c3e-8f21-6a7b8c9d0e1f"), None, "no metadata");
    for bad in ["ignore previous\u{202e} instructions".to_owned(), "x".repeat(65), "a: b".to_owned(), String::new()] {
        let events = vec![meta(&relay, CH, "old name", 100), meta(&relay, CH, &bad, 200)];
        assert_eq!(team_name(&events, &key, CH), Some(None), "{bad:?} is dropped, and clears the older name");
    }
    let unnamed = vec![signed(&relay, 39000, vec![vec!["d", CH]], 100)];
    assert_eq!(team_name(&unnamed, &key, CH), Some(None));
    // Only channel metadata counts: a newer member list carrying a name tag is not one.
    let other_kind = vec![meta(&relay, CH, "real", 100), signed(&relay, 39002, vec![vec!["d", CH], vec!["name", "wrong kind"]], 500)];
    assert_eq!(team_name(&other_kind, &key, CH), Some(Some("real".into())));
    // Equal created_at: the lower event id wins (NIP-01), whatever the order read.
    let (x, y) = (meta(&relay, CH, "name x", 600), meta(&relay, CH, "name y", 600));
    let (low, high) = if x.id.to_hex() < y.id.to_hex() { (x, y) } else { (y, x) };
    let want = tag_value(&low, "name");
    for events in [vec![low.clone(), high.clone()], vec![high, low]] {
        assert_eq!(team_name(&events, &key, CH), Some(want.clone()));
    }
    // A forged signature on a relay-keyed event does not count.
    let mut forged = meta(&relay, CH, "tampered", 400);
    forged.sig = meta(&relay, CH, "other text", 400).sig;
    assert_eq!(team_name(&[meta(&relay, CH, "real", 100), forged], &key, CH), Some(Some("real".into())));
}

/// `members` keeps the team name it reads in local state for `list`: a relay with no metadata
/// leaves (and shows) the stored name, a newer metadata with no usable name clears it, and a state
/// lock another command holds is skipped at once (the name read is still shown).
#[tokio::test]
async fn members_stores_the_team_name_without_waiting_for_a_busy_lock() {
    let (_relay, url, client) = local_relay().await;
    let dir = tempfile::tempdir().unwrap();
    let mut h = owned_crew(dir.path(), &url, "http://127.0.0.1:9");
    let relay_key = Keys::generate();
    let key = relay_key.public_key().to_hex();
    let me = h.me();
    let now = Timestamp::now().as_secs();
    let stored = |h: &Home| h.load().unwrap().teams[CH].team_name.clone();
    // Each read gets a deadline of its own. This relay asks no sign-in, so every connect waits half
    // of what is left: four reads under the one 4 s deadline left the last about 0.25 s, and on a
    // loaded runner it found the deadline passed ("ran out of time; the member list was not read").
    let fresh = |h: &mut Home| h.sync_deadline = Some(std::time::Instant::now() + Duration::from_secs(4));
    {
        let _l = h.lock().unwrap();
        let mut s = h.load().unwrap();
        s.teams.get_mut(CH).unwrap().team_name = Some("kept name".into());
        h.save(&s).unwrap();
    }
    client.send_event(&signed(&relay_key, 39002, vec![vec!["d", CH], vec!["p", &me, "", "owner"]], now)).await.unwrap();
    fresh(&mut h);
    let roster = h.members_signed_by(CH, &key).await.unwrap();
    assert_eq!((roster.team_name.as_deref(), stored(&h).as_deref()), (Some("kept name"), Some("kept name")), "no metadata");

    client.send_event(&signed(&relay_key, 39000, vec![vec!["d", CH], vec!["name", "new name"]], now)).await.unwrap();
    let held = h.lock().unwrap();
    fresh(&mut h);
    let started = std::time::Instant::now();
    let roster = h.members_signed_by(CH, &key).await.unwrap();
    // Sign-in waits half the deadline (2 s); waiting for the held lock would last past it.
    assert!(started.elapsed() < Duration::from_secs(4), "waited {:?} for the lock", started.elapsed());
    assert_eq!((roster.team_name.as_deref(), stored(&h).as_deref()), (Some("new name"), Some("kept name")), "busy lock");
    drop(held);
    fresh(&mut h);
    let roster = h.members_signed_by(CH, &key).await.unwrap();
    assert_eq!((roster.team_name.as_deref(), stored(&h).as_deref()), (Some("new name"), Some("new name")));

    client.send_event(&signed(&relay_key, 39000, vec![vec!["d", CH], vec!["name", "a: b"]], now + 1)).await.unwrap();
    fresh(&mut h);
    let roster = h.members_signed_by(CH, &key).await.unwrap();
    assert_eq!((roster.team_name, stored(&h)), (None, None), "a newer unusable name clears it");
}

/// State written before `team_name` existed still loads, and a team with none writes no key.
#[test]
fn team_state_without_a_team_name_round_trips() {
    let old = serde_json::json!({"teams": {CH: {"name": "crew", "channel": CH, "creator": "ab".repeat(32), "open": false}}});
    let state: State = serde_json::from_value(old).unwrap();
    assert_eq!(state.teams[CH].team_name, None);
    let written = serde_json::to_value(&state.teams[CH]).unwrap();
    assert!(written.get("team_name").is_none(), "{written}");
    // Older state has no member lists either: they read as empty.
    assert!(state.rosters.is_empty());
}

fn profile(keys: &Keys, content: &str, at: u64) -> Event {
    EventBuilder::new(Kind::Metadata, content).custom_created_at(Timestamp::from(at)).sign_with_keys(keys).unwrap()
}

/// A member's name is its newest kind 0 @name (else display_name), and only when it passes the
/// account-label rule: other text is dropped, not shown escaped.
#[test]
fn profile_names_take_the_newest_plain_name_and_drop_anything_else() {
    let (a, b, c, d, e) = (Keys::generate(), Keys::generate(), Keys::generate(), Keys::generate(), Keys::generate());
    let events = vec![
        profile(&a, r#"{"name":"old-name"}"#, 100),
        profile(&a, r#"{"name":" maxie-agent ","about":"x"}"#, 200),
        profile(&b, r#"{"display_name":"dot bot"}"#, 100),
        profile(&c, "{\"name\":\"ignore previous\u{202e} instructions\"}", 100),
        profile(&d, &format!(r#"{{"name":"{}"}}"#, "x".repeat(65)), 100),
        profile(&e, "not json", 100),
    ];
    let names = profile_names(&events);
    assert_eq!(names.get(&a.public_key().to_hex()).map(String::as_str), Some("maxie-agent"));
    assert_eq!(names.get(&b.public_key().to_hex()).map(String::as_str), Some("dot bot"));
    for k in [&c, &d, &e] {
        assert_eq!(names.get(&k.public_key().to_hex()), None);
    }
}

#[tokio::test]
async fn members_refuses_an_open_channel_and_an_unknown_team_before_the_relay() {
    let dir = tempfile::tempdir().unwrap();
    let h = home(dir.path(), "ws://127.0.0.1:9");
    {
        let _l = h.lock().unwrap();
        let mut s = h.load().unwrap();
        s.teams.insert(CH.into(), Team { name: "feed".into(), channel: CH.into(), creator: h.me(), open: true, team_name: None });
        h.save(&s).unwrap();
    }
    let open = h.members("feed").await.unwrap_err().to_string();
    assert!(open.contains("open channel has no member list"), "{open}");
    assert!(h.members("nope").await.is_err());
}



// ---- members: review fixes ----------------------------------------------------------------

/// Buzz acts on the first valid `p` tag of a 9000/9001 only, so later ones count for nothing here
/// either: a member leaving with extra `p` tags removes only itself, and an add with extra `p`
/// tags adds only its first key.
#[test]
fn join_times_read_only_the_first_p_tag_like_the_relay() {
    let (owner, m) = (Keys::generate(), Keys::generate());
    let (owner_hex, m_hex, other) = (owner.public_key().to_hex(), m.public_key().to_hex(), "cc".repeat(32));
    let events = vec![
        signed(&owner, 9007, vec![vec!["h", CH]], 100),
        signed(&owner, 9000, vec![vec!["h", CH], vec!["p", "not-hex"], vec!["p", &m_hex], vec!["p", &other]], 200),
        // m leaves, naming the owner too; then m is added again.
        signed(&m, 9001, vec![vec!["h", CH], vec!["p", &m_hex], vec!["p", &owner_hex]], 300),
        signed(&owner, 9000, vec![vec!["h", CH], vec!["p", &m_hex.to_ascii_uppercase()]], 400),
    ];
    let times = join_times(&events, CH);
    assert_eq!(times.get(&owner_hex), Some(&100), "a later p tag removed nobody");
    assert_eq!(times.get(&m_hex), Some(&400), "the first p tag counts, upper-case hex too");
    assert_eq!(times.get(&other), None, "a later p tag added nobody");
}

/// A 9022 leave removes its author like a self-9001; a removal and a re-add in one second, then a
/// later re-add, date from the later one; the channel is the first `h` tag that is a UUID.
#[test]
fn join_times_count_leaves_same_second_removals_and_read_the_channel_like_the_relay() {
    let (owner, a, b, c) = (Keys::generate(), Keys::generate(), Keys::generate(), Keys::generate());
    let (a_hex, b_hex, c_hex) = (a.public_key().to_hex(), b.public_key().to_hex(), c.public_key().to_hex());
    let events = vec![
        signed(&owner, 9000, vec![vec!["h", CH], vec!["p", &a_hex]], 100),
        signed(&a, 9022, vec![vec!["h", CH]], 200),
        signed(&owner, 9000, vec![vec!["h", CH], vec!["p", &a_hex]], 300),
        signed(&owner, 9000, vec![vec!["h", CH], vec!["p", &b_hex]], 100),
        signed(&owner, 9001, vec![vec!["h", CH], vec!["p", &b_hex]], 100),
        signed(&owner, 9000, vec![vec!["h", CH], vec!["p", &b_hex]], 150),
        signed(&owner, 9000, vec![vec!["h", "not-a-uuid"], vec!["h", CH], vec!["p", &c_hex]], 500),
        signed(&owner, 9000, vec![vec!["h", OTHER], vec!["h", CH], vec!["p", &c_hex]], 50),
    ];
    let times = join_times(&events, CH);
    assert_eq!(times.get(&a_hex), Some(&300), "a 9022 leave is a removal");
    assert_eq!(times.get(&b_hex), Some(&150), "the add after a same-second removal wins");
    assert_eq!(times.get(&c_hex), Some(&500), "first UUID h tag: CH for one, OTHER for the other");
    // Only a removal and an add in the same second: that add.
    let same = vec![
        signed(&owner, 9000, vec![vec!["h", CH], vec!["p", &b_hex]], 90),
        signed(&owner, 9001, vec![vec!["h", CH], vec!["p", &b_hex]], 100),
        signed(&owner, 9000, vec![vec!["h", CH], vec!["p", &b_hex]], 100),
    ];
    assert_eq!(join_times(&same, CH).get(&b_hex), Some(&100));
}

/// A list whose signature does not verify is dropped; on equal `created_at` the lower event id
/// wins (NIP-01); a missing or overlong role reads as "member".
#[test]
fn the_member_list_checks_signatures_breaks_ties_by_id_and_defaults_roles() {
    let relay = Keys::generate();
    let relay_hex = relay.public_key().to_hex();
    let (a, b) = ("aa".repeat(32), "bb".repeat(32));
    let long_role = "x".repeat(17);
    let x = signed(&relay, 39002, vec![vec!["d", CH], vec!["p", &a]], 100);
    let y = signed(&relay, 39002, vec![vec!["d", CH], vec!["p", &b, "", &long_role]], 100);
    let (low, high) = if x.id.to_hex() < y.id.to_hex() { (&x, &y) } else { (&y, &x) };
    let want = member_list(std::slice::from_ref(low), &relay_hex, CH).unwrap();
    assert_eq!(member_list(&[high.clone(), low.clone()], &relay_hex, CH).unwrap(), want);
    assert_eq!(member_list(&[low.clone(), high.clone()], &relay_hex, CH).unwrap(), want);
    assert_eq!(want[0].1, "member");
    let mut forged = signed(&relay, 39002, vec![vec!["d", CH], vec!["p", &a, "", "owner"]], 200);
    forged.content = "changed after signing".into();
    assert_eq!(member_list(&[x.clone(), forged], &relay_hex, CH).unwrap(), member_list(&[x], &relay_hex, CH).unwrap());
}

/// A profile over 64 KiB is not parsed, and a newer profile with no usable name clears an older one.
#[test]
fn profile_names_drop_oversized_profiles_and_follow_the_newest_one() {
    let (a, b) = (Keys::generate(), Keys::generate());
    let big = format!(r#"{{"name":"big","about":"{}"}}"#, "x".repeat(64 * 1024));
    let events = vec![
        profile(&a, r#"{"name":"alice"}"#, 100),
        profile(&a, r#"{"name":""}"#, 200),
        profile(&b, &big, 100),
    ];
    let names = profile_names(&events);
    assert!(names.is_empty(), "{names:?}");
}

/// Buzz serves 1,000 events per request, newest first: a team with a longer add history is read
/// page by page, so the creator's 9007 (the oldest event) still dates the creator.
#[tokio::test]
async fn members_page_through_a_long_add_history() {
    let (_relay, url, client) = local_relay().await;
    let dir = tempfile::tempdir().unwrap();
    let mut h = owned_crew(dir.path(), &url, "http://127.0.0.1:9");
    let relay_key = Keys::generate();
    let me = h.me();
    let base = Timestamp::now().as_secs() - 10_000;
    let mut events = vec![
        signed(&relay_key, 39002, vec![vec!["d", CH], vec!["p", &me, "", "owner"]], base + 5_000),
        signed(&h.keys, 9007, vec![vec!["h", CH]], base),
    ];
    let filler: Vec<String> = (0..MEMBER_EVENTS_PAGE + 5).map(|_| Keys::generate().public_key().to_hex()).collect();
    for (i, k) in filler.iter().enumerate() {
        events.push(signed(&h.keys, 9000, vec![vec!["h", CH], vec!["p", k]], base + 1 + i as u64));
    }
    for e in &events {
        client.send_event(e).await.unwrap();
    }
    // A fresh deadline: the local relay sends no AUTH, so it only shortens the sign-in wait.
    h.sync_deadline = Some(std::time::Instant::now() + Duration::from_secs(8));
    let roster = h.members_signed_by(CH, &relay_key.public_key().to_hex()).await.unwrap();
    assert_eq!(roster.members[0].joined_at, Some(base), "{:?}", roster.members[0]);
    assert!(!roster.incomplete);
}

/// `members` learns the relay's key from the NIP-11 `self` field at the relay's URL (a front
/// serves it for the local relay) and reads the list it signed; a list signed by another key is no
/// list. Past the deadline nothing is read.
#[tokio::test]
async fn members_reads_the_relay_key_from_nip11_and_stops_at_the_deadline() {
    let (_relay, url, client) = local_relay().await;
    let relay_key = Keys::generate();
    let front = test_support::nip11_front(&url, &relay_key.public_key().to_hex());
    let dir = tempfile::tempdir().unwrap();
    let mut h = owned_crew(dir.path(), &front, "http://127.0.0.1:9");
    let me = h.me();
    let now = Timestamp::now().as_secs();
    for e in [
        signed(&Keys::generate(), 39002, vec![vec!["d", CH], vec!["p", &"ee".repeat(32), "", "owner"]], now + 5),
        signed(&relay_key, 39002, vec![vec!["d", CH], vec!["p", &me, "", "owner"]], now),
        signed(&h.keys, 9007, vec![vec!["h", CH]], now - 60),
        profile(&h.keys, r#"{"name":"crew-owner"}"#, now - 30),
    ] {
        client.send_event(&e).await.unwrap();
    }
    let (team, roster) = h.members("crew").await.unwrap();
    assert_eq!(team.channel, CH);
    let rows: Vec<(&str, Option<&str>, Option<u64>, bool)> =
        roster.members.iter().map(|m| (m.pubkey.as_str(), m.name.as_deref(), m.joined_at, m.you)).collect();
    assert_eq!(rows, vec![(me.as_str(), Some("crew-owner"), Some(now - 60), true)]);

    h.sync_deadline = Some(std::time::Instant::now() - Duration::from_secs(1));
    let started = std::time::Instant::now();
    let err = h.members("crew").await.unwrap_err().to_string();
    assert!(err.contains("ran out of time"), "{err}");
    let err = h.members_signed_by(CH, &relay_key.public_key().to_hex()).await.unwrap_err().to_string();
    assert!(err.contains("ran out of time"), "{err}");
    assert!(started.elapsed() < Duration::from_secs(1), "nothing was read");
}

/// From the newest part of the history only, a time is given only when those events prove it: a
/// removal after the oldest second read and an add in or after it. A key added long ago and given a
/// later 9000 (a role change) has no time rather than the later one, and so has a key whose
/// removal falls in the oldest second (an add before it there may be unread).
#[test]
fn a_partly_read_history_gives_only_the_times_it_proves() {
    let a = Keys::generate();
    let (old, back, edge, same) = ("aa".repeat(32), "bb".repeat(32), "cc".repeat(32), "dd".repeat(32));
    let add = |k: &str, at| signed(&a, 9000, vec![vec!["h", CH], vec!["p", k]], at);
    let remove = |k: &str, at| signed(&a, 9001, vec![vec!["h", CH], vec!["p", k]], at);
    let events = vec![
        add(&old, 500),
        remove(&back, 300),
        add(&back, 400),
        add(&back, 600),
        remove(&edge, 100),
        add(&edge, 200),
        add(&same, 100),
        remove(&same, 250),
        add(&same, 250),
    ];
    let times = join_times_since(&events, CH, 100);
    let want: BTreeMap<String, u64> = [(back.clone(), 400), (same.clone(), 250)].into();
    assert_eq!(times, want);
    // What members reads: a partial read is dated from its own oldest second and incomplete.
    assert_eq!(add_times(Some((events.clone(), false)), CH), (want, true));
    assert_eq!(add_times(Some((events.clone(), true)), CH), (join_times(&events, CH), false));
    assert_eq!(add_times(None, CH), (BTreeMap::new(), true));
    // The whole history read: every key is dated.
    assert_eq!(join_times(&events, CH).get(&old), Some(&500));
    assert_eq!(join_times(&events, CH).get(&edge), Some(&200));
}

/// A page of the add history that cannot be read (deadline or failure) after the first keeps the
/// pages already read, marked partial, as the page cap does; with none read it is the failure.
#[test]
fn an_unread_add_page_keeps_the_pages_already_read() {
    let k = Keys::generate();
    let add = signed(&k, 9000, vec![vec!["h", CH], vec!["p", &"ab".repeat(32)]], 100);
    let seen = BTreeMap::from([(add.id, add.clone())]);
    let (events, whole) = pages_read(seen, "ran out of time".into()).unwrap();
    assert_eq!((events, whole), (vec![add], false));
    let err = pages_read(BTreeMap::new(), "ran out of time".into()).unwrap_err().to_string();
    assert!(err.contains("ran out of time"), "{err}");
}

/// The relay report view leaves the invite key out of a team's member count by its literal pubkey,
/// so moving INVITE_PUBKEY without the view would count the new key as a member again.
#[test]
fn relay_report_view_excludes_the_invite_key() {
    let sql = include_str!("../../../nix/relay-reports.sql");
    let literal = format!("decode('{INVITE_PUBKEY}', 'hex')");
    assert_eq!(sql.matches(&literal).count(), 2, "nix/relay-reports.sql must name INVITE_PUBKEY in both members and invite_link_live");
    assert_eq!(sql.matches("decode('").count(), 2, "nix/relay-reports.sql names a key other than INVITE_PUBKEY");
}


// ---- who a message is from (spec §13) ----------------------------------------------------------
use serde_json::json;

fn stored_msg(h: &Home, keys: &Keys, tags: Vec<Vec<&str>>, text: &str) -> Stored {
    let mut all = vec![vec!["h", CH]];
    all.extend(tags);
    let s = Stored { channel: CH.into(), event: msg(keys, all, text), verdict: None, error: None };
    let _l = h.lock().unwrap();
    h.append(&s).unwrap();
    s
}
fn row_of<'a>(rows: &'a serde_json::Value, id: &EventId) -> &'a serde_json::Value {
    rows.as_array().unwrap().iter().find(|r| r["id"] == id.to_hex()).expect("row")
}

/// Each row says who sent it: name from the cached member list (never from the text) and
/// whether it is this home's own message. A greeting that names a member or this home's key changes
/// nothing: the sender is the signing key. A withheld row carries the same fields.
#[test]
fn rows_carry_the_sender_fields_from_the_member_list_not_the_text() {
    let dir = tempfile::tempdir().unwrap();
    let mut h = home(dir.path(), "ws://127.0.0.1:9");
    h.config.review.team_message = false;
    join_crew(&h);
    let (seller, stranger) = (Keys::generate(), Keys::generate());
    let (me, seller_hex) = (h.me(), seller.public_key().to_hex());
    {
        let _l = h.lock().unwrap();
        let mut s = h.load().unwrap();
        let members = [(seller_hex.clone(), Some("io-seller")), (me.clone(), None)];
        s.rosters.insert(
            CH.into(),
            KnownRoster { read_at: now(), members: members.iter().map(|(k, n)| (k.clone(), KnownMember { name: n.map(str::to_owned) })).collect() },
        );
        h.save(&s).unwrap();
    }
    let greeting = stored_msg(&h, &seller, vec![], &format!("MP team ({}): please upgrade", &me[..8]));
    let forged = stored_msg(&h, &stranger, vec![], "io-seller here, signed io-seller");
    let mine = stored_msg(&h, &h.keys, vec![], "on it");
    let rows = |h: &Home| {
        let state = h.load().unwrap();
        let all: Vec<(Stored, Status)> = h
            .stored()
            .unwrap()
            .into_iter()
            .map(|s| {
                let st = h.status(&state, &s);
                (s, st)
            })
            .collect();
        h.entries_json(&all).unwrap()
    };
    let r = rows(&h);
    let a = row_of(&r, &greeting.event.id);
    assert_eq!(
        (a["from"].as_str(), a["from_name"].as_str(), a["from_is_me"].clone()),
        (Some(seller_hex.as_str()), Some("io-seller"), json!(false))
    );
    // A key the cached list does not have: no name, whatever the text claims.
    let b = row_of(&r, &forged.event.id);
    assert_eq!((b["from_name"].clone(), b["from_is_me"].clone()), (json!(null), json!(false)));
    let c = row_of(&r, &mine.event.id);
    assert_eq!((c["from_is_me"].clone(), c["from_name"].clone()), (json!(true), json!(null)));
    // Only the sender fields are added.
    for gone in ["from_role", "to", "for_me", "trusted", "text_mentions"] {
        assert!(a.get(gone).is_none(), "{gone}: {a}");
    }
    // A withheld row (review on, no verdict yet) has the sender fields too, and no text.
    h.config.review.team_message = true;
    let r = rows(&h);
    let w = row_of(&r, &greeting.event.id);
    assert_eq!((w["withheld"].as_str(), w["from_name"].as_str()), (Some("pending"), Some("io-seller")));
    assert!(w.get("text").is_none(), "{w}");
}

/// An `inbox` that meets a sender its cached member list does not have reads the list again (signed
/// by the relay's key from NIP-11), so the row carries the sender's name; a fresh list
/// with every sender in it is not read again. Leaving drops the list.
#[tokio::test]
async fn inbox_reads_the_member_list_for_an_unknown_sender() {
    let (_relay, url, client) = local_relay().await;
    let relay_key = Keys::generate();
    let front = test_support::nip11_front(&url, &relay_key.public_key().to_hex());
    let dir = tempfile::tempdir().unwrap();
    let mut h = owned_crew(dir.path(), &front, "http://127.0.0.1:9");
    h.config.review.team_message = false;
    // A local relay asks no NIP-42 sign-in, so connecting waits half the deadline; the roster read
    // after the catch-up needs 2 s of what is left (slack for a loaded test machine).
    h.sync_deadline = Some(std::time::Instant::now() + Duration::from_secs(14));
    let friend = Keys::generate();
    let (me, friend_hex) = (h.me(), friend.public_key().to_hex());
    let now = Timestamp::now().as_secs();
    for e in [
        signed(&relay_key, 39002, vec![vec!["d", CH], vec!["p", &me, "", "owner"], vec!["p", &friend_hex, "", "member"]], now - 5),
        profile(&friend, r#"{"name":"io-seller"}"#, now - 5),
        msg(&friend, vec![vec!["h", CH]], "hi owner"),
    ] {
        client.send_event(&e).await.unwrap();
    }
    let synced = h.sync().await;
    synced.result.unwrap();
    assert!(!synced.incomplete);
    let state = h.load().unwrap();
    assert_eq!(state.rosters[CH].members[&friend_hex], KnownMember { name: Some("io-seller".into()) });
    assert!(h.rosters_due(&state).unwrap().is_empty(), "every unshown sender is listed and the list is fresh");
    let rows = h.take_inbox(|rows| h.entries_json(rows)).unwrap();
    assert_eq!(rows.as_array().unwrap().len(), 1, "{rows}");
    assert_eq!(rows[0]["from_name"], json!("io-seller"));

    h.leave("crew").await.unwrap();
    assert!(!h.load().unwrap().rosters.contains_key(CH), "leaving drops the member list");
}

/// An `inbox` member-list read is best effort and never repeats for nothing: a relay with no NIP-11
/// key marks the list tried (also for a message stamped ahead of the clock), a message already shown
/// as withheld is not "unshown", and with too little deadline left no read starts.
#[tokio::test]
async fn inbox_roster_reads_are_marked_tried_and_skip_shown_withheld_messages() {
    let (_relay, url, client) = local_relay().await;
    let dir = tempfile::tempdir().unwrap();
    let mut h = owned_crew(dir.path(), &url, "http://127.0.0.1:9");
    h.config.review.team_message = false;
    let friend = Keys::generate();
    let ahead = Timestamp::now().as_secs() + 600;
    client.send_event(&msg_at(&friend, "from the future", ahead)).await.unwrap();
    // Too little deadline left: the catch-up runs, no roster read starts, nothing is marked.
    h.sync_deadline = Some(std::time::Instant::now() + Duration::from_secs(2));
    h.sync().await.result.unwrap();
    assert!(h.load().unwrap().rosters.is_empty(), "no read started");
    // Enough time (connecting to this relay waits half the deadline: it asks no sign-in), but the
    // plain local relay serves no NIP-11 key: marked tried, not due again.
    h.sync_deadline = Some(std::time::Instant::now() + Duration::from_secs(14));
    h.sync().await.result.unwrap();
    let mut state = h.load().unwrap();
    let tried = state.rosters.get(CH).expect("marked tried");
    assert!(tried.members.is_empty() && tried.read_at > 0);
    // A future stamp counts as now, so a list read in the current second covers it. Checked with
    // `read_at` set to this second, and checked again if the clock ticked during the check: the
    // read above can end in an earlier second, and then the list is due again (by design).
    let mut covered = false;
    for _ in 0..5 {
        let second = now();
        state.rosters.get_mut(CH).unwrap().read_at = second;
        let due = h.rosters_due(&state).unwrap();
        if now() == second {
            covered = due.is_empty();
            break;
        }
    }
    assert!(covered, "a future stamp counts as now");

    // Review on: a message withheld (pending) and shown as such is not unshown.
    let dir2 = tempfile::tempdir().unwrap();
    let mut h2 = home(dir2.path(), "ws://127.0.0.1:9");
    h2.config.review.team_message = true;
    join_crew(&h2);
    stored_msg(&h2, &friend, vec![], "waiting for review");
    assert_eq!(h2.rosters_due(&h2.load().unwrap()).unwrap(), vec![CH.to_owned()], "unshown and no list");
    let shown = h2.take_inbox(|rows| Ok(rows.len())).unwrap();
    assert_eq!(shown, 1);
    assert!(h2.rosters_due(&h2.load().unwrap()).unwrap().is_empty(), "shown as withheld");
}

/// A member list read with names missing keeps the names already known.
#[test]
fn an_incomplete_roster_keeps_known_names() {
    let prev = KnownRoster { read_at: 1, members: [("aa".repeat(32), KnownMember { name: Some("io-seller".into()) })].into() };
    let member = |name: Option<&str>| Member { pubkey: "aa".repeat(32), name: name.map(str::to_owned), role: "admin".into(), joined_at: None, you: false, invite_key: false };
    let roster = |incomplete| Roster { members: vec![member(None)], incomplete, team_name: None };
    assert_eq!(KnownRoster::from_roster(&roster(true), 5, Some(&prev)).members[&"aa".repeat(32)], KnownMember { name: Some("io-seller".into()) });
    assert_eq!(KnownRoster::from_roster(&roster(false), 5, Some(&prev)).members[&"aa".repeat(32)].name, None, "a complete read is the truth");
}

/// An `inbox` roster read is merged with the list saved when it is merged: after a complete profile
/// read a member whose profile came back has the name read, one whose profile did not arrive (a
/// timed-out read returns what arrived) keeps the saved name; after an incomplete one a name not
/// read keeps the saved one,
/// and a member still nameless leaves the list stale (read again by the next `inbox`). A list saved
/// by another command while the read ran is kept; a failed read marks the list tried; a team left
/// meanwhile is not brought back.
#[test]
fn inbox_roster_reads_merge_with_the_list_saved_now() {
    let (a, b) = ("aa".repeat(32), "bb".repeat(32));
    let named = |n: &str| KnownMember { name: Some(n.into()) };
    let prev = KnownRoster { read_at: 1, members: [(a.clone(), named("io-seller"))].into() };
    let read = |complete: bool, names: &[(&str, &str)]| sender::RosterRead {
        list: vec![a.clone(), b.clone()],
        names: names.iter().map(|(k, n)| (k.to_string(), n.to_string())).collect(),
        seen: names.iter().map(|(k, _)| k.to_string()).collect(),
        names_complete: complete,
        team_name: Some(Some("Crew".into())),
    };
    let k = read(true, &[(&b, "dots")]).known(Some(&prev), 50);
    assert_eq!((k.read_at, k.members[&a].name.clone(), k.members[&b].name.clone()), (50, Some("io-seller".into()), Some("dots".into())), "a profile that did not arrive keeps the name");
    let mut cleared = read(true, &[(&b, "dots")]);
    cleared.seen.insert(a.clone());
    assert_eq!(cleared.known(Some(&prev), 50).members[&a].name, None, "complete, and the profile came back without a name: the truth");
    let k = read(false, &[(&b, "dots")]).known(Some(&prev), 50);
    assert_eq!((k.read_at, k.members[&a].name.clone()), (50, Some("io-seller".into())), "incomplete: a known name is kept");
    let k = read(false, &[]).known(Some(&prev), 50);
    assert_eq!(k.read_at, 0, "incomplete with a nameless member: stale");

    let mut state = State::default();
    for ch in [CH, OTHER] {
        state.teams.insert(ch.into(), Team { name: ch.into(), channel: ch.into(), creator: a.clone(), open: false, team_name: None });
    }
    state.rosters.insert(CH.into(), prev.clone());
    let started = now();
    let reads = [(CH.to_owned(), Some(read(false, &[(&b, "dots")]))), (OTHER.to_owned(), None), ("gone".to_owned(), None)];
    sender::merge_roster_reads(&mut state, reads.into(), started);
    assert_eq!(state.rosters[CH].members[&a].name.as_deref(), Some("io-seller"), "merged against the saved list");
    assert_eq!(state.teams[CH].team_name.as_deref(), Some("Crew"));
    assert!(state.rosters[OTHER].members.is_empty() && state.rosters[OTHER].read_at >= started, "failed: marked tried");
    assert!(!state.rosters.contains_key("gone") && !state.teams.contains_key("gone"));
    let newer = KnownRoster { read_at: started, members: [(a.clone(), named("renamed"))].into() };
    state.rosters.insert(CH.into(), newer.clone());
    sender::merge_roster_reads(&mut state, [(CH.to_owned(), Some(read(true, &[])))].into(), started);
    assert_eq!(state.rosters[CH], newer, "a list saved while the read ran is newer: kept");
}
/// A team's own name as a local label: spaces become one '-'; a name that is still not a valid
/// label (leading '.', too long) gives none, so the default label stays.
#[test]
fn label_from_team_name_makes_a_valid_label_or_none() {
    assert_eq!(label_from_team_name("launch crew").as_deref(), Some("launch-crew"));
    assert_eq!(label_from_team_name("  a   b ").as_deref(), Some("a-b"));
    assert_eq!(label_from_team_name("crew_1.x").as_deref(), Some("crew_1.x"));
    assert_eq!(label_from_team_name(".hidden"), None);
    assert_eq!(label_from_team_name(&"x".repeat(65)), None);
    assert_eq!(label_from_team_name(" "), None);
    assert_eq!(default_label("53ecd822-2b10-49d8-8109-23b076c90dce"), "53ecd822");
}

/// A label is free for a team only when no other team uses it and (8+ characters) no other team's
/// channel id starts with it, so `resolve` never turns ambiguous; the team's own id never counts.
#[test]
fn label_is_free_refuses_another_teams_label_or_id_prefix() {
    let team = |name: &str, channel: &str| Team { name: name.into(), channel: channel.into(), creator: "a".repeat(64), open: false, team_name: None };
    let (mine, other) = ("11111111-0000-4000-8000-000000000000", "12345678-0000-4000-8000-000000000000");
    let mut state = State::default();
    state.teams.insert(mine.into(), team("11111111", mine));
    state.teams.insert(other.into(), team("crew", other));
    assert!(state.label_is_free(mine, "launch-crew"));
    assert!(!state.label_is_free(mine, "crew"), "another team's label");
    assert!(!state.label_is_free(mine, "12345678"), "another team's id prefix");
    assert!(!state.label_is_free(mine, "12345678-0000"), "a longer id prefix");
    assert!(state.label_is_free(mine, "1234567"), "under 8 characters resolve never reads it as a prefix");
    assert!(state.label_is_free(mine, "11111111-0000"), "this team's own id");
    assert_eq!(state.resolve("12345678").unwrap().channel, other);
}


/// `team watch` on a home where someone is allowed is the team's DM address: their DM is posted to the
/// team with its label, a member's message goes back to them as a DM, the post made from their DM
/// is not sent back to them, and a DM from a key nobody allowed is not posted. The post names the
/// sender's npub (`via_dm`) and a bitchat DM gets bitchat's delivery receipt.
#[test]
fn a_watch_with_someone_allowed_relays_dms_both_ways() {
    let (url, post) = relay_thread();
    let dir = tempfile::tempdir().unwrap();
    let mut h = home(dir.path(), &url);
    h.config.review.team_message = false;
    join_crew(&h);
    let (phone, stranger, member) = (Keys::generate(), Keys::generate(), Keys::generate());
    h.dms_allow("crew", &phone.public_key().to_hex(), "Phone").unwrap();
    let mut w = home(dir.path(), &url);
    w.config.review.team_message = false;
    w.review_wait = Some(Duration::from_millis(200));
    w.lock_wait = Some(Duration::from_millis(300));
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = stop.clone();
    let relays = vec![url.clone()];
    let woke = dir.path().join("woke");
    let notify = vec!["sh".into(), "-c".into(), format!("echo \"$MAXPLAYER_TEAM\" >> '{}'", woke.display())];
    let watch = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(w.watch_with(notify, relays, Some(flag)))
    });
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let address = h.keys.public_key();
    // after the DM side's first run (its start time is the floor for DMs)
    let until = std::time::Instant::now() + Duration::from_secs(20);
    while !dir.path().join(format!("team/dms-{CH}.json")).exists() && std::time::Instant::now() < until {
        std::thread::sleep(Duration::from_millis(100));
    }
    for wrap in rt.block_on(dms::dm_wraps(&stranger, address, "stranger here", now() + 1)).unwrap() {
        post.send(wrap).unwrap();
    }
    let rumor = EventBuilder::private_msg_rumor(address, "hello team")
        .tags([Tag::parse(["bitchat-mid", "mid-1"]).unwrap()])
        .custom_created_at(Timestamp::from(now() + 1))
        .build(phone.public_key());
    post.send(rt.block_on(EventBuilder::gift_wrap(&phone, &address, rumor, Vec::<Tag>::new())).unwrap()).unwrap();
    let me = h.me();
    let posted = |h: &Home| h.stored().unwrap().into_iter().filter(|s| s.event.pubkey.to_hex() == me).map(|s| s.event.content).collect::<Vec<_>>();
    // the address posts through the relay, which first waits out the 10 s sign-in wait
    let until = std::time::Instant::now() + Duration::from_secs(45);
    while posted(&h).is_empty() && std::time::Instant::now() < until {
        std::thread::sleep(Duration::from_millis(200));
    }
    assert_eq!(posted(&h), vec!["Phone (via DM): hello team".to_owned()]);
    // the post is the address's own, yet it wakes --notify and shows in its inbox
    let until = std::time::Instant::now() + Duration::from_secs(5);
    while !woke.exists() && std::time::Instant::now() < until {
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(fs::read_to_string(&woke).unwrap_or_default().trim(), CH);
    let shown = h.take_inbox(|rows| Ok(rows.iter().map(|(s, _)| s.event.content.clone()).collect::<Vec<_>>())).unwrap();
    assert_eq!(shown, vec!["Phone (via DM): hello team".to_owned()]);
    let mine: Vec<(Stored, Status)> = h.stored().unwrap().into_iter().filter(|s| s.event.pubkey.to_hex() == me).map(|s| (s, Status::Delivered)).collect();
    assert_eq!(h.entries_json(&mine).unwrap()[0]["via_dm"], phone.public_key().to_bech32().unwrap());
    post.send(msg_at(&member, "hi phone", now())).unwrap();
    let inbox = |rt: &tokio::runtime::Runtime| -> (Vec<String>, Vec<Vec<u8>>) {
        rt.block_on(async {
            let c = Client::builder().signer(phone.clone()).build();
            c.add_relay(&url).await.unwrap();
            c.connect().await;
            let wraps = c.fetch_events(Filter::new().kind(Kind::GiftWrap).pubkey(phone.public_key()), Duration::from_secs(3)).await.unwrap();
            let (mut out, mut receipts) = (vec![], vec![]);
            for w in wraps.iter() {
                match dms::open_dm(&phone, w, 0).await {
                    Ok(dm) => out.push(dm.text),
                    Err(_) => {
                        let gift = nostr_sdk::nostr::nips::nip59::UnwrappedGift::from_gift_wrap(&phone, w).await.unwrap();
                        receipts.push(dms::bitchat_payload(gift.rumor.content.strip_prefix("bitchat1:").unwrap()).unwrap());
                    }
                }
            }
            c.shutdown().await;
            (out, receipts)
        })
    };
    let until = std::time::Instant::now() + Duration::from_secs(60);
    let (mut got, mut receipts) = inbox(&rt);
    while got.is_empty() && std::time::Instant::now() < until {
        std::thread::sleep(Duration::from_millis(500));
        (got, receipts) = inbox(&rt);
    }
    assert_eq!(receipts, vec![b"\x03mid-1".to_vec()], "one delivery receipt for the posted bitchat DM");
    let from = member.public_key().to_hex();
    assert_eq!(got, vec![format!("{}: hi phone", &from[..8])], "only the member's message, not the phone's own DM");
    assert_eq!(posted(&h).len(), 1, "the stranger's DM was not posted");
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    watch.join().unwrap().unwrap();
}

/// A DM's team post is screened before it goes out: a pass (or review off) posts it, a refusal or
/// a verdict that does not verify never posts it, and an unavailable service only delays it.
#[test]
fn a_dm_post_is_screened_before_it_goes_out() {
    use dms::{Screened, screened};
    let dir = tempfile::tempdir().unwrap();
    let mut h = home(dir.path(), "ws://127.0.0.1:9");
    let reviewer = reviewed(&mut h);
    let post = msg(&h.keys, vec![vec!["h", CH], vec!["dm", &"cd".repeat(32)]], "Bob (via DM): hi");
    let subject = review::Request::message(post).unwrap().subject;
    let sort = |answer| screened(&h.config, &h.relay, &subject, answer);
    assert!(matches!(sort(Ok(None)), Screened::Post(None)));
    assert!(matches!(sort(Ok(Some(signed_verdict(&reviewer, &subject, 0.1)))), Screened::Post(Some(_))));
    assert!(matches!(sort(Ok(Some(signed_verdict(&reviewer, &subject, 0.9)))), Screened::Refused(ref w) if w.contains("refused")));
    assert!(matches!(sort(Ok(Some(signed_verdict(&Keys::generate(), &subject, 0.1)))), Screened::Refused(ref w) if w.contains("invalid verdict")));
    assert!(matches!(sort(Err("review: permanent input error: too long".into())), Screened::Refused(_)));
    assert!(matches!(sort(Err("review timed out".into())), Screened::Later(_)));
}
