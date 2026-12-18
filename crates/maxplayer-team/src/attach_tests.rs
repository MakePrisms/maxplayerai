//! Team attachments end to end on a local relay and a local Blossom fixture
//! (docs/specs/team-attachment-send-fetch.md §9): send with files, the setting checked before
//! anything is uploaded, fetch gated on stored or missing screening verdicts, `accept-verdict` for
//! attachments, per-reader trust, and the download's hash, type and placement checks.
use super::*;
use maxplayer_core::team_attachments as ta;
use nostr_relay_builder::prelude::{LocalRelay, RateLimit, RelayBuilder};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::Read as _;
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

const CH: &str = "0b0e5f1c-9d4a-4c3e-8f21-6a7b8c9d0e1f";

/// A Blossom server for tests: `PUT /upload` stores the body under its hash and answers a
/// descriptor (refusing a kind the relay refuses); `GET /media/<x>.<ext>` with a `Nostr`
/// authorization serves it, or the `tamper` bytes for that hash.
struct Media {
    origin: String,
    puts: Arc<AtomicUsize>,
    gets: Arc<AtomicUsize>,
    tamper: Arc<Mutex<HashMap<String, Vec<u8>>>>,
    /// Fields to overwrite in the next upload descriptors (a lying relay).
    descriptor: Arc<Mutex<Option<serde_json::Value>>>,
}
fn media() -> Media {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let (puts, gets) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let blobs: Arc<Mutex<HashMap<String, Vec<u8>>>> = Arc::default();
    let tamper: Arc<Mutex<HashMap<String, Vec<u8>>>> = Arc::default();
    let descriptor: Arc<Mutex<Option<serde_json::Value>>> = Arc::default();
    let (p, g, t, d) = (puts.clone(), gets.clone(), tamper.clone(), descriptor.clone());
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut conn) = conn else { continue };
            let mut buf = Vec::new();
            let mut chunk = [0u8; 65536];
            let at = loop {
                if let Some(at) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break at;
                }
                match conn.read(&mut chunk) {
                    Ok(0) | Err(_) => break usize::MAX,
                    Ok(n) => buf.extend_from_slice(&chunk[..n]),
                }
            };
            if at == usize::MAX {
                continue;
            }
            let head = String::from_utf8_lossy(&buf[..at]).to_string();
            let lower = head.to_ascii_lowercase();
            let header = |name: &str| {
                lower.lines().find_map(|l| l.strip_prefix(&format!("{name}: ")).map(|v| v.trim().to_string()))
            };
            let len: usize = header("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
            let mut body = buf[at + 4..].to_vec();
            while body.len() < len {
                match conn.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => body.extend_from_slice(&chunk[..n]),
                }
            }
            let authorized = header("authorization").is_some_and(|v| v.starts_with("nostr "));
            let first = head.lines().next().unwrap_or_default().to_string();
            let (status, payload) = if !authorized {
                (401, br#"{"error":"authentication failed"}"#.to_vec())
            } else if first.starts_with("PUT /upload ") {
                p.fetch_add(1, Ordering::SeqCst);
                let x = hex::encode(Sha256::digest(&body));
                match ta::classify(&body[..body.len().min(ta::SNIFF_BYTES)]) {
                    _ if header("x-sha-256").as_deref() != Some(x.as_str()) => (401, br#"{"error":"authentication failed"}"#.to_vec()),
                    ta::Sniff::Refused(m) => (415, format!(r#"{{"error":"disallowed content type: {m}"}}"#).into_bytes()),
                    ta::Sniff::Accepted { mime, .. } => {
                        let url = format!("/media/{x}.{}", ta::extension(&mime));
                        let mut reply = serde_json::json!({"url": url, "sha256": x, "size": body.len(), "type": mime, "uploaded": 0});
                        if let Some(serde_json::Value::Object(fields)) = d.lock().unwrap().clone() {
                            for (k, v) in fields {
                                reply[k] = v;
                            }
                        }
                        blobs.lock().unwrap().insert(x, body);
                        (200, reply.to_string().into_bytes())
                    }
                }
            } else if let Some(rest) = first.strip_prefix("GET /media/") {
                g.fetch_add(1, Ordering::SeqCst);
                let x = rest.split('.').next().unwrap_or_default().to_string();
                match t.lock().unwrap().get(&x).cloned().or_else(|| blobs.lock().unwrap().get(&x).cloned()) {
                    Some(bytes) => (200, bytes),
                    None => (404, br#"{"error":"not found"}"#.to_vec()),
                }
            } else {
                (404, Vec::new())
            };
            let _ = write!(conn, "HTTP/1.1 {status} x\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", payload.len());
            let _ = conn.write_all(&payload);
        }
    });
    Media { origin, puts, gets, tamper, descriptor }
}

fn png(seed: u8) -> Vec<u8> {
    let mut b = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 13, b'I', b'H', b'D', b'R'];
    b.resize(400, seed);
    b
}
fn mp4() -> Vec<u8> {
    let mut b = vec![0, 0, 0, 0x18, b'f', b't', b'y', b'p', b'i', b's', b'o', b'm', 0, 0, 2, 0, b'i', b's', b'o', b'm', b'm', b'p', b'4', b'1'];
    b.resize(600, 0);
    b
}
fn sha(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// A verdict for one attachment, bound to `input` (the blob's hash, unless a test breaks it).
fn attachment_verdict(reviewer: &Keys, subject: &maxplayer_core::review::Subject, input: &str, outcome: std::result::Result<f64, &str>) -> Event {
    let (status, results, error_code) = match outcome {
        Ok(unsafe_p) => {
            let probabilities = [("safe".to_owned(), 1.0 - unsafe_p), ("unsafe".to_owned(), unsafe_p)].into_iter().collect();
            let c = maxplayer_core::review::Classification {
                classifier: maxplayer_core::review::CLASSIFIER.into(),
                version: maxplayer_core::review::CLASSIFIER_VERSION.into(),
                label: if unsafe_p >= 0.5 { "unsafe" } else { "safe" }.into(),
                probabilities,
            };
            ("ok", vec![c], None)
        }
        Err(code) => ("error", vec![], Some(code.to_owned())),
    };
    let verdict = maxplayer_core::review::Review {
        schema: 1,
        subject: subject.clone(),
        input_sha256: input.into(),
        status: status.into(),
        results,
        file_issue: None,
        asset_coverage: None,
        unscreened_paths: vec![],
        error_code,
    };
    let draft = maxplayer_core::review::review_draft(&verdict).unwrap();
    maxplayer_core::gateway::nostr::event_builder(&draft).unwrap().sign_with_keys(reviewer).unwrap()
}
fn message_verdict(reviewer: &Keys, event: &Event, unsafe_p: f64) -> Event {
    let subject = review::Request::message(event.clone()).unwrap().subject;
    attachment_verdict(reviewer, &subject, &"aa".repeat(32), Ok(unsafe_p))
}

struct World {
    _relay: LocalRelay,
    client: Client,
    relay_key: Keys,
    media: Media,
    sender: Home,
    reader: Home,
    reviewer: Keys,
    files: tempfile::TempDir,
    _homes: (tempfile::TempDir, tempfile::TempDir),
}
impl World {
    async fn new() -> Self {
        let relay = LocalRelay::new(RelayBuilder::default().rate_limit(RateLimit { max_reqs: 500, notes_per_minute: 1_000_000 }));
        relay.run().await.unwrap();
        let url = relay.url().await.to_string();
        let client = Client::new(Keys::generate());
        client.add_relay(&url).await.unwrap();
        client.connect().await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        let relay_key = Keys::generate();
        let front = test_support::nip11_front(&url, &relay_key.public_key().to_hex());
        let media = media();
        let homes = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let join = |h: &Home| {
            let _l = h.lock().unwrap();
            let mut s = h.load().unwrap();
            s.teams.insert(CH.into(), Team { name: "crew".into(), channel: CH.into(), creator: "ab".repeat(32), open: false, team_name: None });
            h.save(&s).unwrap();
        };
        let mut sender = Home::open(homes.0.path(), &front).unwrap();
        sender.media_origin = Some(media.origin.clone());
        join(&sender);
        let mut reader = Home::open(homes.1.path(), &front).unwrap();
        reader.media_origin = Some(media.origin.clone());
        let reviewer = Keys::generate();
        reader.config.review.reviewers.insert(reader.relay.clone(), reviewer.public_key().to_hex());
        reader.config.privacy.service_pubkey = Some(reviewer.public_key().to_hex());
        reader.config.review.timeout_seconds = 1;
        join(&reader);
        let world = Self { _relay: relay, client, relay_key, media, sender, reader, reviewer, files: tempfile::tempdir().unwrap(), _homes: homes };
        world.setting(&["image", "file"], 0).await;
        world
    }
    /// The relay's signed setting for the team, `later` seconds after now.
    async fn setting(&self, types: &[&str], later: u64) {
        let mut tag = vec![ATTACHMENTS_TAG];
        tag.extend_from_slice(types);
        let e = EventBuilder::new(Kind::Custom(CHANNEL_METADATA_KIND), "")
            .tags([Tag::parse(["d", CH]).unwrap(), Tag::parse(tag).unwrap()])
            .custom_created_at(Timestamp::from(Timestamp::now().as_secs() + later))
            .sign_with_keys(&self.relay_key)
            .unwrap();
        self.client.send_event(&e).await.unwrap();
    }
    fn file(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let p = self.files.path().join(name);
        fs::write(&p, bytes).unwrap();
        p
    }
    /// Send `files` from the sender and give the reader the message with a passing (or refused)
    /// message verdict. Returns the event.
    async fn deliver(&mut self, text: &str, files: &[(&str, Vec<u8>)], message_unsafe: f64) -> Event {
        let paths: Vec<PathBuf> = files.iter().map(|(n, b)| self.file(n, b)).collect();
        self.go();
        let sent = self.sender.send_with("crew", text, &paths).await.unwrap();
        let event = self.sender.stored().unwrap().into_iter().find(|s| s.event.id.to_hex() == sent.id).unwrap().event;
        let verdict = message_verdict(&self.reviewer, &event, message_unsafe);
        let _l = self.reader.lock().unwrap();
        self.reader.append(&Stored { channel: CH.into(), event: event.clone(), verdict: Some(verdict), error: None }).unwrap();
        event
    }
    /// Store a verdict for one attachment of `event` in the reader's journal.
    fn verdict(&self, event: &Event, x: &str, input: &str, outcome: std::result::Result<f64, &str>) -> String {
        let request = review::Request::attachment(event.clone(), x).unwrap();
        let v = attachment_verdict(&self.reviewer, &request.subject, input, outcome);
        let _l = self.reader.lock().unwrap();
        let mut s = self.reader.load().unwrap();
        s.attachment_verdicts.insert(request.subject.event, v.clone());
        self.reader.save(&s).unwrap();
        v.id.to_hex()
    }
    /// A fresh deadline for the next call: the local relay asks for no sign-in, so a connection
    /// waits half of what is left for one (as the other local-relay tests do).
    fn go(&mut self) {
        let at = Some(std::time::Instant::now() + Duration::from_secs(5));
        self.sender.sync_deadline = at;
        self.reader.sync_deadline = at;
    }
    /// A message the sender signs with these `imeta` tags as given (for shapes `send` never
    /// makes), delivered to the reader with a passing message verdict.
    fn post_raw(&self, imetas: Vec<Vec<String>>) -> Event {
        let mut tags = vec![Tag::parse(["h", CH]).unwrap()];
        tags.extend(imetas.into_iter().map(|t| Tag::parse(t).unwrap()));
        let event = EventBuilder::new(Kind::Custom(9), "").tags(tags).sign_with_keys(&self.sender.keys).unwrap();
        let verdict = message_verdict(&self.reviewer, &event, 0.01);
        let _l = self.reader.lock().unwrap();
        self.reader.append(&Stored { channel: CH.into(), event: event.clone(), verdict: Some(verdict), error: None }).unwrap();
        event
    }
    fn dir(&self) -> PathBuf {
        self.reader.root.join("team").join("files").join(CH)
    }
}

#[tokio::test]
async fn send_checks_files_and_the_setting_before_uploading_anything() {
    let mut w = World::new().await;
    let (photo, notes) = (png(1), b"hello team".to_vec());
    // A missing second file is refused before the first is uploaded.
    w.go();
    let sent = w.sender.send_with("crew", "look", &[w.file("photo.png", &photo), w.files.path().join("missing.txt")]).await;
    assert!(sent.is_err());
    assert_eq!(w.media.puts.load(Ordering::SeqCst), 0);
    w.go();
    let sent = w.sender.send_with("crew", "look", &[w.file("photo.png", &photo), w.file("notes.txt", &notes)]).await.unwrap();
    assert_eq!(w.media.puts.load(Ordering::SeqCst), 2);
    let kinds: Vec<(&str, &str, u64)> = sent.attachments.iter().map(|a| (a.kind.as_str(), a.filename.as_str(), a.size)).collect();
    assert_eq!(kinds, vec![("image", "photo.png", 400), ("file", "notes.txt", 10)]);
    let event = w.sender.stored().unwrap().pop().unwrap().event;
    let imetas: Vec<ta::Imeta> = ta::imetas(&event, &w.sender.relay).into_iter().map(|m| m.unwrap()).collect();
    assert_eq!(imetas[0].sha256, sha(&photo));
    assert_eq!(imetas[0].url, format!("/media/{}.png", sha(&photo)));
    assert_eq!(imetas[1].mime, "application/octet-stream");
    assert_eq!(imetas[1].filename.as_deref(), Some("notes.txt"));
    // Video is off in this team: refused locally with the enable command, nothing uploaded.
    w.go();
    let err = w.sender.send_with("crew", "", &[w.file("clip.mp4", &mp4())]).await.unwrap_err().to_string();
    assert!(err.contains("video attachments are disabled in team crew"), "{err}");
    assert!(err.contains("maxplayer team settings crew --attachments image,video,file"), "{err}");
    assert_eq!(w.media.puts.load(Ordering::SeqCst), 2);
    // Five files, a symlink, and no text without files are refused before the relay.
    let five: Vec<PathBuf> = (0..5).map(|i| w.file(&format!("p{i}.png"), &png(i))).collect();
    w.go();
    assert!(w.sender.send_with("crew", "x", &five).await.unwrap_err().to_string().contains("at most 4"));
    std::os::unix::fs::symlink(w.files.path().join("photo.png"), w.files.path().join("link.png")).unwrap();
    w.go();
    assert!(w.sender.send_with("crew", "x", &[w.files.path().join("link.png")]).await.unwrap_err().to_string().contains("symlink"));
    w.go();
    assert!(w.sender.send_with("crew", "", &[]).await.is_err());
    // An attachment-only message: empty content, one imeta.
    w.go();
    let sent = w.sender.send_with("crew", "", &[w.file("only.png", &png(9))]).await.unwrap();
    let event = w.sender.stored().unwrap().into_iter().find(|s| s.event.id.to_hex() == sent.id).unwrap().event;
    assert_eq!(event.content, "");
    assert_eq!(ta::imetas(&event, &w.sender.relay).len(), 1);
    // The sender fetches their own attachment without any screening.
    w.go();
    let own = w.sender.fetch("crew", &sent.id, None, None).await.unwrap();
    assert_eq!(own.files.len(), 1, "{:?}", own.held);
    assert_eq!(own.files[0].screening, "review_off");
}

/// A team's 39000 signed before the relay had the setting carries no `attachments` tag. That is
/// the default (image, video, file), as the relay enforces a team whose setting was never chosen:
/// `send --attach` uploads a video. A bare tag (an owner's explicit none) still refuses locally,
/// with the enable command, and uploads nothing.
/// Mutation: read a missing tag as none, or a bare tag as the default → RED.
#[tokio::test]
async fn send_reads_metadata_without_the_setting_tag_as_the_default() {
    let mut w = World::new().await;
    let old = EventBuilder::new(Kind::Custom(CHANNEL_METADATA_KIND), "")
        .tags([Tag::parse(["d", CH]).unwrap(), Tag::parse(["name", "crew"]).unwrap()])
        .custom_created_at(Timestamp::from(Timestamp::now().as_secs() + 10))
        .sign_with_keys(&w.relay_key)
        .unwrap();
    w.client.send_event(&old).await.unwrap();
    w.go();
    let sent = w.sender.send_with("crew", "look", &[w.file("clip.mp4", &mp4())]).await.unwrap();
    assert_eq!(sent.attachments.len(), 1);
    assert_eq!(w.media.puts.load(Ordering::SeqCst), 1, "uploaded");
    w.setting(&[], 20).await;
    w.go();
    let err = w.sender.send_with("crew", "look", &[w.file("photo.png", &png(1))]).await.unwrap_err().to_string();
    assert!(err.contains("image attachments are disabled in team crew"), "{err}");
    assert!(err.contains("maxplayer team settings crew --attachments image"), "{err}");
    assert_eq!(w.media.puts.load(Ordering::SeqCst), 1, "nothing more uploaded");
}

#[tokio::test]
async fn fetch_needs_a_passing_or_accepted_verdict_and_places_files_safely() {
    let mut w = World::new().await;
    let (photo, notes) = (png(1), b"hello team".to_vec());
    let event = w.deliver("look", &[("photo.png", photo.clone()), ("notes.txt", notes.clone())], 0.01).await;
    let id = event.id.to_hex();
    w.verdict(&event, &sha(&photo), &sha(&photo), Ok(0.01));
    let refused = w.verdict(&event, &sha(&notes), &sha(&notes), Ok(0.99));
    // inbox/log show both, from the journal only.
    let rows = w.reader.entries_json(&w.reader.log("crew").unwrap()).unwrap();
    let shown: Vec<(String, String)> = rows[0]["attachments"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| (a["type"].as_str().unwrap().to_owned(), a["screening"].as_str().unwrap().to_owned()))
        .collect();
    assert_eq!(shown, vec![("image".into(), "passed".into()), ("file".into(), "refused".into())]);

    w.go();
    let got = w.reader.fetch("crew", &id[..12], None, None).await.unwrap();
    assert_eq!(got.files.len(), 1);
    let file = &got.files[0];
    assert_eq!((file.index, file.screening.as_str(), file.mime.as_str()), (1, "passed", "image/png"));
    let path = w.dir().join(format!("{}.png", sha(&photo)));
    assert_eq!(file.path, path.to_string_lossy());
    assert_eq!(fs::read(&path).unwrap(), photo);
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(got.held.len(), 1);
    let reason = &got.held[0].reason;
    assert!(reason.starts_with("attachment 2 refused: unsafe 990000 ppm"), "{reason}");
    assert!(reason.contains(&format!("maxplayer team accept-verdict crew {id} {refused}")), "{reason}");
    assert_eq!(w.media.gets.load(Ordering::SeqCst), 1);

    // A person accepts the refused attachment; the photo already on disk is reused.
    w.reader.accept_verdict("crew", &id, &refused).unwrap();
    w.go();
    let got = w.reader.fetch("crew", &id, None, None).await.unwrap();
    assert!(got.held.is_empty(), "{:?}", got.held);
    let states: Vec<&str> = got.files.iter().map(|f| f.screening.as_str()).collect();
    assert_eq!(states, vec!["passed", "accepted"]);
    assert!(got.files[1].path.ends_with(&format!("{}.bin", sha(&notes))));
    assert_eq!(w.media.gets.load(Ordering::SeqCst), 2, "the photo was not downloaded again");
    // `--out` into another directory; a symlinked one is refused.
    let out = tempfile::tempdir().unwrap();
    w.go();
    let got = w.reader.fetch("crew", &id, Some(1), Some(out.path())).await.unwrap();
    assert_eq!(got.files[0].path, out.path().join(format!("{}.png", sha(&photo))).to_string_lossy());
    let link = w.files.path().join("out-link");
    std::os::unix::fs::symlink(out.path(), &link).unwrap();
    w.go();
    assert!(w.reader.fetch("crew", &id, Some(1), Some(&link)).await.is_err());
    // An index past the end, and a message that is withheld, are refused.
    w.go();
    assert!(w.reader.fetch("crew", &id, Some(3), None).await.is_err());
    let withheld = w.deliver("bad words", &[("x.png", png(2))], 0.99).await;
    w.go();
    let err = w.reader.fetch("crew", &withheld.id.to_hex(), None, None).await.unwrap_err().to_string();
    assert_eq!(err, "message is withheld (refused)");
}

#[tokio::test]
async fn unscreenable_unbound_and_missing_verdicts_hold_attachments_back() {
    let mut w = World::new().await;
    let notes = b"second file".to_vec();
    let event = w.deliver("", &[("notes.txt", notes.clone())], 0.01).await;
    let id = event.id.to_hex();
    // A verdict for other bytes is never used: the reader asks, nobody answers, it times out.
    w.verdict(&event, &sha(&notes), &"bb".repeat(32), Ok(0.01));
    w.go();
    let got = w.reader.fetch("crew", &id, None, None).await.unwrap();
    assert!(got.files.is_empty());
    assert!(got.held[0].reason.contains("no screening verdict yet (the content service may not screen attachments yet)"), "{:?}", got.held);
    assert_eq!(w.media.gets.load(Ordering::SeqCst), 0);
    // Cannot be screened: held with the override; accepted, it is fetched.
    let unscreenable = w.verdict(&event, &sha(&notes), &sha(&notes), Err("unsupported_input"));
    w.go();
    let got = w.reader.fetch("crew", &id, None, None).await.unwrap();
    assert!(got.held[0].reason.contains("cannot be screened (unsupported_input)"), "{:?}", got.held);
    assert_eq!(got.held[0].screening, "unscreenable");
    w.reader.accept_verdict("crew", &id, &unscreenable).unwrap();
    w.go();
    let got = w.reader.fetch("crew", &id, None, None).await.unwrap();
    assert_eq!(got.files[0].screening, "accepted");
    // Any other error cannot be accepted.
    let other = w.deliver("", &[("other.txt", b"third".to_vec())], 0.01).await;
    let unavailable = w.verdict(&other, &sha(b"third"), &sha(b"third"), Err("provider_unavailable"));
    assert!(w.reader.accept_verdict("crew", &other.id.to_hex(), &unavailable).is_err());
}

#[tokio::test]
async fn a_trusted_team_skips_screening_and_the_setting_still_applies() {
    let mut w = World::new().await;
    let (photo, notes) = (png(3), b"trusted notes".to_vec());
    let event = w.deliver("", &[("photo.png", photo.clone()), ("notes.txt", notes.clone())], 0.01).await;
    let id = event.id.to_hex();
    assert_eq!(w.reader.trust("crew").unwrap().1, Trust::Screen);
    w.reader.set_trust("crew", Trust::Trust).unwrap();
    let asked = w.reader.load().unwrap().review_times.len();
    w.go();
    let got = w.reader.fetch("crew", &id, None, None).await.unwrap();
    assert_eq!(w.reader.load().unwrap().review_times.len(), asked, "no verdict was asked for");
    assert_eq!(got.trust, Trust::Trust);
    let states: Vec<&str> = got.files.iter().map(|f| f.screening.as_str()).collect();
    assert_eq!(states, vec!["trusted", "trusted"]);
    assert_eq!(w.reader.list_json().unwrap()["teams"][CH]["attachments_trust"], "trust");
    // Back to screen: the journal keeps `trusted` as history, but a fetch needs a verdict again.
    w.reader.set_trust("crew", Trust::Screen).unwrap();
    let rows = w.reader.entries_json(&w.reader.log("crew").unwrap()).unwrap();
    assert_eq!(rows[0]["attachments"][0]["screening"], "trusted");
    w.go();
    let got = w.reader.fetch("crew", &id, Some(1), None).await.unwrap();
    assert!(got.files.is_empty(), "{:?}", got.files);
    // The team turns files off: a trusted reader still cannot fetch one.
    w.reader.set_trust("crew", Trust::Trust).unwrap();
    w.setting(&["image"], 1).await;
    w.go();
    let got = w.reader.fetch("crew", &id, None, None).await.unwrap();
    assert_eq!(got.files.len(), 1);
    assert_eq!(got.held[0].reason, "file attachments are disabled in team crew");
}

#[tokio::test]
async fn downloads_are_verified_and_never_overwrite() {
    let mut w = World::new().await;
    let (photo, notes) = (png(5), b"placed notes".to_vec());
    let event = w.deliver("", &[("photo.png", photo.clone()), ("notes.txt", notes.clone())], 0.01).await;
    let id = event.id.to_hex();
    w.verdict(&event, &sha(&photo), &sha(&photo), Ok(0.01));
    w.verdict(&event, &sha(&notes), &sha(&notes), Ok(0.01));
    // The relay serves other bytes for the photo; something else already sits at the notes' path.
    w.media.tamper.lock().unwrap().insert(sha(&photo), png(6));
    fs::create_dir_all(w.dir()).unwrap();
    fs::write(w.dir().join(format!("{}.bin", sha(&notes))), b"not these bytes").unwrap();
    w.go();
    let got = w.reader.fetch("crew", &id, None, None).await.unwrap();
    assert!(got.files.is_empty());
    let reasons: Vec<&str> = got.held.iter().map(|h| h.reason.as_str()).collect();
    assert_eq!(reasons[0], "attachment 1: hash mismatch");
    assert!(reasons[1].contains("exists and is not this attachment"), "{reasons:?}");
    let left: Vec<String> = fs::read_dir(w.dir()).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    assert_eq!(left, vec![format!("{}.bin", sha(&notes))], "no partial file is left");
    // With the relay honest again and the path free, both are fetched.
    w.media.tamper.lock().unwrap().clear();
    fs::remove_file(w.dir().join(format!("{}.bin", sha(&notes)))).unwrap();
    w.go();
    let got = w.reader.fetch("crew", &id, None, None).await.unwrap();
    assert_eq!(got.files.len(), 2, "{:?}", got.held);
}

/// `allowed` in `inbox` and `log` follows the last setting read: an older version's `None` (a
/// 39000 without the tag) is the default, so an image is allowed and audio is not; an explicit set
/// is taken as it is; a team never read shows no `allowed`.
/// Mutation: read `None` as none, or as every type → RED.
#[tokio::test]
async fn inbox_allowed_reads_an_old_missing_setting_as_the_default() {
    let w = World::new().await;
    let x = "ab".repeat(32);
    let event = w.post_raw(vec![imeta(&x, "png", "image/png", 10, "a.png"), imeta(&x, "mp3", "audio/mpeg", 10, "a.mp3")]);
    let stored = Stored { channel: CH.into(), event, verdict: None, error: None };
    let allowed = |setting: Option<Option<Vec<String>>>| {
        let mut s = w.reader.load().unwrap();
        s.attachment_settings.clear();
        if let Some(setting) = setting {
            s.attachment_settings.insert(CH.into(), setting);
        }
        w.reader.attachments(&s, &stored).iter().map(|a| a.allowed).collect::<Vec<_>>()
    };
    assert_eq!(allowed(Some(None)), [Some(true), Some(false)]);
    assert_eq!(allowed(Some(Some(vec![]))), [Some(false), Some(false)]);
    assert_eq!(allowed(Some(Some(vec!["audio".into()]))), [Some(false), Some(true)]);
    assert_eq!(allowed(None), [None, None]);
}

#[test]
fn a_state_without_the_attachment_fields_loads_and_leaving_forgets_trust() {
    let dir = tempfile::tempdir().unwrap();
    let h = Home::open(dir.path(), "ws://127.0.0.1:9").unwrap();
    fs::write(h.path("state.json"), r#"{"teams":{},"accepted":{}}"#).unwrap();
    let mut s = h.load().unwrap();
    assert!(s.attachment_verdicts.is_empty() && s.attachment_trust.is_empty());
    assert_eq!(s.trust(CH), Trust::Screen);
    s.teams.insert(CH.into(), Team { name: "crew".into(), channel: CH.into(), creator: "ab".repeat(32), open: false, team_name: None });
    s.attachment_trust.insert(CH.into(), Trust::Trust);
    s.attachment_settings.insert(CH.into(), Some(vec!["image".into()]));
    s.forget_team(CH);
    assert!(s.attachment_trust.is_empty() && s.attachment_settings.is_empty() && s.teams.is_empty());
    assert!(Trust::parse("both").is_err());
}

fn imeta(x: &str, ext: &str, mime: &str, size: usize, name: &str) -> Vec<String> {
    vec![
        "imeta".into(),
        format!("url /media/{x}.{ext}"),
        format!("m {mime}"),
        format!("x {x}"),
        format!("size {size}"),
        format!("filename {name}"),
    ]
}

#[tokio::test]
async fn fetch_names_one_of_more_than_four_and_downloads_a_repeated_file_once() {
    let mut w = World::new().await;
    let photo = png(7);
    // Uploaded once by a normal send, so the blob is on the relay.
    w.deliver("", &[("photo.png", photo.clone())], 0.01).await;
    let x = sha(&photo);
    let five = w.post_raw((0..5).map(|i| imeta(&x, "png", "image/png", photo.len(), &format!("p{i}.png"))).collect());
    let id = five.id.to_hex();
    w.verdict(&five, &x, &x, Ok(0.01));
    w.go();
    let err = w.reader.fetch("crew", &id, None, None).await.unwrap_err().to_string();
    assert!(err.contains("fetch takes at most 4 at once, so name one with <index> (1 to 5)"), "{err}");
    w.go();
    let got = w.reader.fetch("crew", &id, Some(5), None).await.unwrap();
    assert_eq!((got.files.len(), got.files[0].index), (1, 5));
    // The same blob twice in one message: one download, one file.
    let twice = w.post_raw(vec![imeta(&x, "png", "image/png", photo.len(), "a.png"), imeta(&x, "png", "image/png", photo.len(), "b.png")]);
    w.verdict(&twice, &x, &x, Ok(0.01));
    let before = w.media.gets.load(Ordering::SeqCst);
    w.go();
    let got = w.reader.fetch("crew", &twice.id.to_hex(), None, None).await.unwrap();
    assert_eq!(got.files.len(), 1, "{:?}", got.held);
    assert!(w.media.gets.load(Ordering::SeqCst) <= before + 1);
}

#[tokio::test]
async fn an_over_long_or_mislabelled_download_leaves_no_file() {
    let mut w = World::new().await;
    let photo = png(8);
    w.deliver("", &[("photo.png", photo.clone())], 0.01).await;
    let x = sha(&photo);
    // The relay sends more bytes than the message names: cut off, nothing placed.
    let event = w.post_raw(vec![imeta(&x, "png", "image/png", photo.len(), "photo.png")]);
    w.verdict(&event, &x, &x, Ok(0.01));
    let mut longer = photo.clone();
    longer.extend_from_slice(b"more");
    w.media.tamper.lock().unwrap().insert(x.clone(), longer);
    w.go();
    let got = w.reader.fetch("crew", &event.id.to_hex(), None, None).await.unwrap();
    assert!(got.held[0].reason.contains("sent more bytes than the message names"), "{:?}", got.held);
    w.media.tamper.lock().unwrap().clear();
    // A PNG named as a plain file in the message: the bytes are not what the message says.
    let mislabelled = w.post_raw(vec![imeta(&x, "bin", "application/octet-stream", photo.len(), "notes.txt")]);
    w.verdict(&mislabelled, &x, &x, Ok(0.01));
    w.go();
    let got = w.reader.fetch("crew", &mislabelled.id.to_hex(), None, None).await.unwrap();
    assert_eq!(got.held[0].reason, "attachment 1: type mismatch");
    let left = fs::read_dir(w.dir()).map(|d| d.count()).unwrap_or(0);
    assert_eq!(left, 0, "no file and no partial file is left");
}

#[tokio::test]
async fn send_stops_when_the_relay_describes_other_bytes_or_a_disabled_type() {
    let mut w = World::new().await;
    let photo = w.file("photo.png", &png(9));
    let sent_before = w.sender.stored().unwrap().len();
    let x = sha(&png(9));
    for (fields, want) in [
        (serde_json::json!({"size": 1}), "the relay stored different bytes"),
        (serde_json::json!({"sha256": "aa".repeat(32)}), "the relay stored different bytes"),
        (serde_json::json!({"url": format!("https://cdn.example/media/{x}.png")}), "a media URL outside this relay"),
        (serde_json::json!({"type": "video/mp4"}), "video attachments are disabled in team crew"),
    ] {
        *w.media.descriptor.lock().unwrap() = Some(fields);
        w.go();
        let err = w.sender.send_with("crew", "look", std::slice::from_ref(&photo)).await.unwrap_err().to_string();
        assert!(err.contains(want), "{err}");
    }
    assert_eq!(w.sender.stored().unwrap().len(), sent_before, "no message was posted");
}
