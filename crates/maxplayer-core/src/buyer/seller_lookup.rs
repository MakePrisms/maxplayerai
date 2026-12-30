//! `get_seller`: what one seller announces about itself now, and whether it can take a job.
//!
//! Why it exists: a buyer that wants to hire a known seller had no way to ask for its price or its
//! free seats. The announcement (kind 30340) was only on the market page or behind a raw relay read.
//!
//! Read-only. One relay read, and it counts only when the relay finished it: "no announcement" is a
//! statement about the seller, so a read that came back short is an error instead.
use nostr_sdk::prelude::{Event, Filter, Kind, PublicKey, ToBech32};

use super::swarm::SEAT_OFFLINE_SECS;
use super::*;
use crate::gateway::{EventDraft, TagSpec};
use crate::heartbeat::{ParsedHeartbeat, SELLER_HEARTBEAT_D, SELLER_HEARTBEAT_KIND, ServingState};
use crate::home::TargetedAdmission;
use crate::job_lifecycle::clean_seller_reason;
use crate::swarm_relay::SwarmRelay;

/// The most entries of one list in an announcement that are returned. The seller writes them, and
/// the answer goes into an agent's context.
const LIST_MAX: usize = 32;

/// The most time one lookup takes, the read without a sign-in included. The MCP tool and the CLI
/// both wait longer, so the caller gets the reason and not a bare time limit.
pub const LOOKUP_SECS: u64 = 35;

#[derive(Debug, Deserialize)]
struct Params {
    seller_pubkey: String,
}

pub(super) async fn get_seller(context: &Arc<BuyerContext>, id: Value, params: Value) -> Response {
    let seller = match serde_json::from_value::<Params>(params) {
        Ok(params) => PublicKey::parse(params.seller_pubkey.trim()),
        Err(error) => {
            return Response::err(id, CODE_METHOD_NOT_FOUND, format!("get_seller: {error}"));
        }
    };
    let Ok(seller) = seller else {
        // The value is not repeated: a secret key pasted by mistake must not land in a log.
        return Response::err(
            id,
            CODE_METHOD_NOT_FOUND,
            "get_seller: seller_pubkey is not a public key (64 hex characters or npub1...)",
        );
    };
    match read_within(&context.home, seller, Duration::from_secs(LOOKUP_SECS)).await {
        Ok(events) => Response::ok(id, view(&seller, &events, now_unix().max(0) as u64)),
        Err(error) => Response::err(
            id,
            CODE_INTERNAL,
            format!(
                "get_seller: the seller's announcement could not be read, so its state is unknown: {error}"
            ),
        ),
    }
}

async fn read_within(
    home: &MaxplayerHome,
    seller: PublicKey,
    limit: Duration,
) -> Result<Vec<Event>, String> {
    tokio::time::timeout(limit, read(home, seller))
        .await
        .unwrap_or_else(|_| {
            Err(format!(
                "relay {}: no finished read within {}s",
                home.config.relay_url,
                limit.as_secs()
            ))
        })
}

/// The seller's announcement and its profile. Both are public, so a home whose key has no account
/// yet reads them without a sign-in.
async fn read(home: &MaxplayerHome, seller: PublicKey) -> Result<Vec<Event>, String> {
    let refused = match read_from(SwarmRelay::connect(home).await?, seller).await {
        Err(error) if crate::relay_refusal::is_registration_refusal(&error) => error,
        finished => return finished,
    };
    let public = match SwarmRelay::connect_without_sign_in(home).await {
        Ok(relay) => read_from(relay, seller).await,
        Err(error) => Err(error),
    };
    public.map_err(|error| {
        crate::relay_refusal::with_hint(format!(
            "{refused}; the read without a sign-in failed too: {error}"
        ))
    })
}

async fn read_from(relay: SwarmRelay, seller: PublicKey) -> Result<Vec<Event>, String> {
    let events = relay
        .fetch(vec![
            Filter::new()
                .kind(Kind::from(SELLER_HEARTBEAT_KIND))
                .author(seller)
                .identifier(SELLER_HEARTBEAT_D),
            Filter::new().kind(Kind::Metadata).author(seller),
        ])
        .await;
    relay.disconnect().await;
    events
}

/// The answer for `seller` from the events the relay holds at `now`. Pure.
fn view(seller: &PublicKey, events: &[Event], now: u64) -> Value {
    // The relay chose these events: only the seller's own, signed ones count.
    let newest = |kind: u16| {
        events
            .iter()
            .filter(|event| event.kind.as_u16() == kind && event.pubkey == *seller)
            .filter(|event| event.verify().is_ok())
            // NIP-01: of two events of the same second, the lower id is the current one.
            .max_by_key(|event| (event.created_at, std::cmp::Reverse(event.id)))
    };
    let name = newest(Kind::Metadata.as_u16())
        .and_then(|event| crate::profile::parse_kind0_name(&event.content))
        .and_then(|name| clean_seller_reason(&name));
    let (status, note, announcement) = match newest(SELLER_HEARTBEAT_KIND) {
        None => (
            "no_announcement",
            "the relay holds no announcement from this key: it is not a seller on this relay, or it never announced",
            Value::Null,
        ),
        Some(event) => {
            let at = event.created_at.as_secs();
            let age = now.saturating_sub(at);
            let draft = EventDraft::new(
                event.kind.as_u16(),
                event
                    .tags
                    .iter()
                    .map(|tag| TagSpec(tag.as_slice().to_vec()))
                    .collect(),
                &event.content,
            );
            let mut announcement = json!({ "announced_at_unix": at, "age_secs": age });
            match crate::heartbeat::parse_heartbeat(&draft) {
                Ok(beat) => {
                    let (status, note) = standing(&beat, age);
                    describe(&beat, &mut announcement);
                    (status, note, announcement)
                }
                Err(error) => {
                    announcement["error"] = json!(clean_seller_reason(&error.to_string()));
                    (
                        "unreadable",
                        "this version cannot read the seller's announcement; the seller may run a newer or a broken version",
                        announcement,
                    )
                }
            }
        }
    };
    json!({
        "seller_pubkey": seller.to_hex(),
        "npub": seller.to_bech32().ok(),
        "name": name,
        "status": status,
        "note": note,
        "announcement": announcement,
    })
}

/// Whether the seat can take a job sent to it now, as one word and one sentence. Something the
/// announcement does not state never counts against the seller.
fn standing(beat: &ParsedHeartbeat, age: u64) -> (&'static str, &'static str) {
    let targeted = beat.admission.as_ref().map(|admission| admission.targeted);
    // Age first: an old announcement says nothing about the seat now.
    if age > SEAT_OFFLINE_SECS {
        (
            "offline",
            "no announcement for more than 15 minutes; a running seller announces about every 5 minutes",
        )
    } else if !beat.accepting {
        ("not_accepting", "the seller says it takes no new jobs now")
    } else if beat.serving_state == ServingState::NotServing {
        (
            "not_serving",
            "the seller is up, but none of its agents can run a job now",
        )
    } else if targeted == Some(TargetedAdmission::Closed) {
        (
            "no_targeted_jobs",
            "the seller takes no job sent to it by seller_pubkey; it may still claim an untargeted one",
        )
    } else if beat.slots.is_some_and(|slots| slots.free == 0) {
        (
            "busy",
            "every seat is in use now; a job waits until one is free",
        )
    } else if targeted == Some(TargetedAdmission::Named) {
        (
            "named_buyers_only",
            "the seller takes a job sent to it only from buyers on its own list; whether you are on it is not public",
        )
    } else {
        ("available", "the seller can take a job sent to it now")
    }
}

/// The announced facts. `null` or an empty list means the seller did not state it, never "no".
fn describe(beat: &ParsedHeartbeat, out: &mut Value) {
    let list = |values: &[String]| -> Vec<String> {
        values
            .iter()
            .filter_map(|value| clean_seller_reason(value))
            .take(LIST_MAX)
            .collect()
    };
    let text = |value: &Option<String>| value.as_deref().and_then(clean_seller_reason);
    let capability = &beat.capability;
    out["rate_sats"] = json!(beat.rate_sats);
    out["takes_free_jobs"] = json!(beat.takes_no_payment);
    out["accepting"] = json!(beat.accepting);
    out["serving"] = json!(beat.serving_state);
    out["slots_total"] = json!(beat.slots.map(|slots| slots.total));
    out["slots_free"] = json!(beat.slots.map(|slots| slots.free));
    out["jobs_running"] = json!(beat.in_flight);
    out["targeted_jobs"] = json!(beat.admission.as_ref().map(|a| a.targeted.as_str()));
    out["untargeted_jobs"] = json!(beat.admission.as_ref().map(|a| a.pool));
    out["agents"] = json!(list(&beat.agents));
    out["harness_families"] = json!(list(&capability.harness_families));
    out["models"] = capability
        .models
        .iter()
        .filter_map(|entry| {
            Some(json!({
                "family": clean_seller_reason(&entry.family)?,
                "model": clean_seller_reason(&entry.model)?,
            }))
        })
        .take(LIST_MAX)
        .collect();
    out["capabilities"] = json!(list(&capability.capabilities));
    out["harness_variant"] = json!(text(&capability.harness_variant));
    out["hardware"] = json!(text(&capability.hardware));
    out["accepted_mints"] = json!(list(&beat.accepted_mints));
}

#[cfg(test)]
mod tests {
    use nostr_sdk::prelude::{Client, EventBuilder, Keys, Tag, Timestamp};

    use super::*;
    use crate::heartbeat::{HarnessModel, HeartbeatDraft, SeatCapability, SeatSlots, ServingCount};
    use crate::home::AdmissionPolicy;

    const NOW: u64 = 1_800_000_000;

    fn beat() -> HeartbeatDraft {
        HeartbeatDraft::new(true, 1, 21, vec!["https://mint.example".into()])
    }

    fn signed(keys: &Keys, draft: &EventDraft, at: u64) -> Event {
        EventBuilder::new(Kind::from(draft.kind), &draft.content)
            .tags(draft.tags.iter().map(|t| Tag::parse(t.0.clone()).unwrap()))
            .custom_created_at(Timestamp::from(at))
            .sign_with_keys(keys)
            .unwrap()
    }

    fn seen(draft: &HeartbeatDraft, age: u64) -> Value {
        let keys = Keys::generate();
        let event = signed(&keys, &draft.to_event_draft(), NOW - age);
        view(&keys.public_key(), &[event], NOW)
    }

    #[test]
    fn a_full_announcement_is_returned_field_by_field() {
        let draft = beat()
            .with_slots(SeatSlots { total: 3, free: 2 })
            .with_serving(ServingCount {
                available: 1,
                configured: 2,
            })
            .with_agents(vec!["claude".into()])
            .with_admission(AdmissionPolicy {
                pool: false,
                targeted: TargetedAdmission::Open,
            })
            .with_capability(SeatCapability {
                harness_families: vec!["claude-code".into()],
                models: vec![HarnessModel {
                    family: "claude-code".into(),
                    model: "opus".into(),
                }],
                capabilities: vec!["web".into()],
                harness_variant: None,
                hardware: Some("8 cores\n\u{202e}fast".into()),
            });
        let seller = seen(&draft, 60);
        assert_eq!(seller["status"], "available");
        assert_eq!(
            seller["announcement"],
            json!({
                "announced_at_unix": NOW - 60, "age_secs": 60,
                "rate_sats": 21, "takes_free_jobs": false, "accepting": true, "serving": "serving",
                "slots_total": 3, "slots_free": 2, "jobs_running": 1,
                "targeted_jobs": "open", "untargeted_jobs": false,
                "agents": ["claude"], "harness_families": ["claude-code"],
                "models": [{"family": "claude-code", "model": "opus"}], "capabilities": ["web"],
                "harness_variant": null, "hardware": "8 cores fast",
                "accepted_mints": ["https://mint.example"],
            })
        );
    }

    /// An older seller states neither seats nor admission nor a serving count: unknown, not "no".
    #[test]
    fn what_a_seller_does_not_state_does_not_count_against_it() {
        let seller = seen(&beat(), 0);
        assert_eq!(seller["status"], "available");
        for key in [
            "slots_total",
            "slots_free",
            "targeted_jobs",
            "untargeted_jobs",
            "hardware",
        ] {
            assert_eq!(seller["announcement"][key], Value::Null, "{key}");
        }
        assert_eq!(seller["announcement"]["serving"], "unknown");
    }

    /// Rate 0 alone is not an offer to work for free.
    #[test]
    fn free_is_only_what_the_seller_says_is_free() {
        let zero = HeartbeatDraft::new(true, 0, 0, vec!["https://mint.example".into()]);
        assert_eq!(seen(&zero, 0)["announcement"]["takes_free_jobs"], false);
        let free = zero.with_takes_no_payment(true);
        assert_eq!(seen(&free, 0)["announcement"]["takes_free_jobs"], true);
    }

    #[test]
    fn each_reason_a_seller_cannot_take_a_job_has_its_own_status() {
        let closed = HeartbeatDraft::new(false, 0, 21, vec!["https://mint.example".into()]);
        let admits = |targeted| {
            beat().with_admission(AdmissionPolicy {
                pool: true,
                targeted,
            })
        };
        let full = SeatSlots { total: 2, free: 0 };
        for (draft, age, status) in [
            (beat(), SEAT_OFFLINE_SECS, "available"),
            (beat(), SEAT_OFFLINE_SECS + 1, "offline"),
            (closed.clone(), 0, "not_accepting"),
            (closed, SEAT_OFFLINE_SECS + 1, "offline"),
            (
                beat().with_serving(ServingCount {
                    available: 0,
                    configured: 2,
                }),
                0,
                "not_serving",
            ),
            (beat().with_slots(full), 0, "busy"),
            (
                admits(TargetedAdmission::Closed).with_slots(full),
                0,
                "no_targeted_jobs",
            ),
            (admits(TargetedAdmission::Named), 0, "named_buyers_only"),
            (admits(TargetedAdmission::Named).with_slots(full), 0, "busy"),
        ] {
            assert_eq!(seen(&draft, age)["status"], status, "{draft:?} at {age}s");
        }
    }

    #[test]
    fn the_newest_announcement_of_the_seller_itself_counts() {
        let (keys, other) = (Keys::generate(), Keys::generate());
        let at_rate = |rate| {
            HeartbeatDraft::new(true, 0, rate, vec!["https://mint.example".into()]).to_event_draft()
        };
        let events = [
            signed(&keys, &at_rate(5), NOW - 50),
            signed(&keys, &at_rate(7), NOW - 10),
            signed(&keys, &at_rate(6), NOW - 30),
            signed(&other, &at_rate(9), NOW),
        ];
        let seller = view(&keys.public_key(), &events, NOW);
        assert_eq!(seller["announcement"]["rate_sats"], 7);

        // Two of the same second: the lower id counts, in whatever order the relay sends them.
        let mut twins = [
            signed(&keys, &at_rate(1), NOW),
            signed(&keys, &at_rate(2), NOW),
        ];
        twins.sort_by_key(|event| event.id);
        let first = view(&keys.public_key(), &twins, NOW);
        twins.reverse();
        assert_eq!(first, view(&keys.public_key(), &twins, NOW));
        let lower = view(&keys.public_key(), &twins[1..], NOW);
        assert_eq!(first["announcement"], lower["announcement"]);

        // A tampered copy fails its signature and does not count.
        let mut forged = events[0].clone();
        forged.created_at = Timestamp::from(NOW);
        let seller = view(&keys.public_key(), &[events[2].clone(), forged], NOW);
        assert_eq!(seller["announcement"]["rate_sats"], 6);
    }

    #[test]
    fn an_announcement_that_cannot_be_parsed_says_so() {
        let keys = Keys::generate();
        let mut draft = beat().to_event_draft();
        for tag in &mut draft.tags {
            if tag.0[0] == "v" {
                tag.0[1] = "99".into();
            }
        }
        let seller = view(&keys.public_key(), &[signed(&keys, &draft, NOW - 5)], NOW);
        assert_eq!(seller["status"], "unreadable");
        assert_eq!(seller["announcement"]["age_secs"], 5);
        assert!(
            seller["announcement"]["error"]
                .as_str()
                .unwrap()
                .contains("99")
        );
        assert_eq!(seller["announcement"]["rate_sats"], Value::Null);
    }

    #[test]
    fn a_long_list_is_cut() {
        let many = (0..500).map(|n| format!("agent-{n}")).collect();
        let seller = seen(&beat().with_agents(many), 0);
        assert_eq!(
            seller["announcement"]["agents"].as_array().unwrap().len(),
            LIST_MAX
        );
    }

    async fn ask(context: &Arc<BuyerContext>, seller: &str) -> Response {
        let request = Request {
            method: "get_seller".into(),
            params: json!({ "seller_pubkey": seller }),
            id: json!(1),
        };
        dispatch(context, request).await
    }

    #[tokio::test]
    async fn get_seller_reads_the_relay_and_tells_no_answer_from_no_announcement() {
        let relay = crate::test_relay::start_default().await;
        let url = relay.url().await.to_string();
        let root = tempfile::tempdir().expect("tempdir");
        let mut home = crate::home::bootstrap(root.path()).expect("bootstrap home");
        home.config.relay_url = url.clone();
        // The default is the hosted service: a test must never reach it.
        home.config.privacy.git_base = Some("https://127.0.0.1:9/git/".into());
        let (_lock, context, _socket) = bootstrap(home).await.expect("buyer bootstrap");

        let keys = Keys::generate();
        let hex = keys.public_key().to_hex();
        let npub = keys.public_key().to_bech32().unwrap();
        let answer = ask(&context, &hex).await.result.expect("a finished read");
        assert_eq!(answer["status"], "no_announcement");
        assert_eq!(answer["announcement"], Value::Null);
        assert_eq!(answer["npub"], json!(npub));

        let client = Client::new(keys.clone());
        client.add_relay(&url).await.unwrap();
        client.connect().await;
        let now = now_unix() as u64;
        for event in [
            signed(&keys, &beat().to_event_draft(), now),
            EventBuilder::new(Kind::Metadata, r#"{"name":"Ada\nSeller"}"#)
                .sign_with_keys(&keys)
                .unwrap(),
        ] {
            client.send_event(&event).await.expect("publish");
        }
        client.disconnect().await;

        for key in [&hex, &npub] {
            let answer = ask(&context, key).await.result.expect("a finished read");
            assert_eq!(answer["seller_pubkey"], json!(hex));
            assert_eq!(answer["name"], "Ada Seller");
            assert_eq!(answer["status"], "available");
            assert_eq!(answer["announcement"]["rate_sats"], 21);
        }

        // A wrong key is refused, and never repeated.
        use nostr_sdk::prelude::ToBech32 as _;
        let secret = Keys::generate().secret_key().to_bech32().unwrap();
        let refused = ask(&context, &secret)
            .await
            .error
            .expect("not a public key");
        assert!(!refused.message.contains(&secret), "{}", refused.message);

        relay.shutdown();
        let error = ask(&context, &hex)
            .await
            .error
            .expect("no relay, no answer");
        assert!(error.message.contains("unknown"), "{}", error.message);
    }

    /// A relay that takes the connection and then says nothing must not outlast the MCP deadline.
    #[tokio::test]
    async fn a_silent_relay_ends_the_lookup_with_a_reason() {
        let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let root = tempfile::tempdir().expect("tempdir");
        let mut home = crate::home::bootstrap(root.path()).expect("bootstrap home");
        home.config.relay_url = format!("ws://{}", silent.local_addr().unwrap());
        let started = std::time::Instant::now();
        let error = read_within(&home, Keys::generate().public_key(), Duration::from_secs(1))
            .await
            .unwrap_err();
        assert!(error.contains("no finished read within 1s"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    /// A new buyer looks before it links an account: the relay refuses its sign-in in the middle of
    /// the read, and the announcement is public.
    #[tokio::test]
    async fn a_key_the_relay_does_not_know_can_still_look_up_a_seller() {
        use crate::seller_node::p_gate_relay_fixture::{PGateRelay, ScriptedFrame};
        // The read is on its way when the refusal comes, so the first one never ends.
        let relay = PGateRelay::start(Duration::from_millis(300)).await;
        relay.refuse_auth_and_close();
        let keys = Keys::generate();
        let event = signed(&keys, &beat().to_event_draft(), now_unix() as u64);
        relay.script(
            |filter| filter["kinds"] == json!([SELLER_HEARTBEAT_KIND]),
            vec![
                vec![ScriptedFrame::WithholdEose],
                vec![ScriptedFrame::Event(serde_json::to_value(&event).unwrap())],
            ],
        );
        let root = tempfile::tempdir().expect("tempdir");
        let mut home = crate::home::bootstrap(root.path()).expect("bootstrap home");
        home.config.relay_url = relay.url();
        let events = read(&home, keys.public_key()).await.expect("a public read");
        assert_eq!(events, [event]);
    }
}
