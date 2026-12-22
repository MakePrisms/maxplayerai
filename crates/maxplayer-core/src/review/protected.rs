//! Protected buyer lane. Never invoke the legacy gate on failure.
use super::{
    Pass, Subject,
    enrollment::{self, Pin},
    private,
    scan::{Profile, ResultStatus, Verdict},
    wire::{self, Transport},
};
use crate::{
    home::MaxplayerHome,
    job_lifecycle::{OfferView, ResultView},
    reviewer::malware::Inventory,
};
use nostr_sdk::{
    nostr::nips::nip44,
    prelude::{Client, Event, JsonUtil, Keys, PublicKey, Timestamp},
};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::time::{Instant, timeout_at};

const INVALID: &str = "review: malware incomplete; missing or invalid evidence; delivery held";
const PENDING: &str = "review: malware pending; delivery held; check this request again";
const BLOCK: &str = "review: malware detected; delivery blocked; no override";

fn dir(home: &MaxplayerHome, s: &Subject) -> PathBuf {
    home.root
        .join("delivery-scans")
        .join(&s.offer)
        .join(&s.event)
}
fn write(path: &Path, keys: &Keys, event: &Event) -> Result<(), String> {
    let cipher = nip44::encrypt(
        keys.secret_key(),
        &keys.public_key(),
        event.as_json(),
        nip44::Version::V2,
    )
    .map_err(|_| INVALID)?;
    enrollment::create_once(path, cipher.as_bytes()).map_err(|_| INVALID.into())
}
fn read(path: &Path, keys: &Keys) -> Result<Event, String> {
    let cipher = std::fs::read_to_string(path).map_err(|_| INVALID)?;
    let json =
        nip44::decrypt(keys.secret_key(), &keys.public_key(), cipher).map_err(|_| INVALID)?;
    Event::from_json(json).map_err(|_| INVALID.into())
}

fn authenticate(
    keys: &Keys,
    pin: &Pin,
    subject: &Subject,
    profile: Profile,
    request: &Event,
    event: &Event,
) -> Result<Verdict, String> {
    if request.pubkey != keys.public_key()
        || private::is_private(request) != pin.private
        || subject.offer != pin.job
    {
        return Err(INVALID.into());
    }
    let reviewer = PublicKey::from_hex(&pin.reviewer).map_err(|_| INVALID)?;
    Verdict::verify(event, request, &reviewer, subject, profile).map_err(|_| INVALID.into())
}

fn decision(
    v: &Verdict,
    inv: &Inventory,
    id: &str,
    pin: &Pin,
    accept: Option<&str>,
    authorized: bool,
    now: u64,
) -> Result<Pass, String> {
    match v.malware {
        ResultStatus::Detected => return Err(BLOCK.into()),
        ResultStatus::Incomplete { ref reason } => {
            return Err(format!(
                "review: malware incomplete ({reason:?}); delivery held; no override"
            ));
        }
        _ => (),
    }
    let count = v.check_inventory(inv, now).map_err(|_| INVALID)?;
    if matches!(v.malware, ResultStatus::Unscanned { .. }) != authorized {
        return Err(format!(
            "review: malware unscanned; {count}/{} files scanned; verdict {id}; delivery held pending trusted human confirmation",
            inv.files()
        ));
    }
    let mut accepted = None;
    if let Some(p) = &v.prompt {
        if p.partial
            || p.unsafe_probability >= pin.review.reject_at_or_above_ppm as f64 / 1_000_000.0
        {
            if accept != Some(id) {
                return Err(format!(
                    "{}: protected prompt verdict {id}; delivery held",
                    super::VERDICT_REFUSED_PREFIX
                ));
            }
            accepted = Some((p.unsafe_probability * 1_000_000.0).round() as u32);
        }
    }
    if accept.is_some() && accepted.is_none() {
        return Err(INVALID.into());
    }
    Ok(Pass {
        event_id: id.into(),
        accepted_unsafe_ppm: accepted,
        unscreened_paths: vec![],
    })
}

// A new nonce is permitted only after an authenticated, terminal infrastructure
// refusal. Keep every attempt, including encrypted replies, across restarts.
// A buyer wait timeout is not a refusal and never advances the chain.
const RETRIES: usize = 2;
fn retryable(v: &Verdict) -> bool {
    use super::scan::Reason;
    matches!(
        v.malware,
        ResultStatus::Incomplete {
            reason: Reason::QueueFull | Reason::Unavailable
        }
    ) && v.proof.is_none()
        && v.prompt.is_none()
}

fn current(
    home: &MaxplayerHome,
    keys: &Keys,
    pin: &Pin,
    subject: &Subject,
    profile: Profile,
) -> Result<(PathBuf, usize), String> {
    let root = dir(home, subject);
    let mut path = root.clone();
    let mut seen = std::collections::HashSet::new();
    for n in 0..=RETRIES {
        if path.join("request").try_exists().map_err(|_| INVALID)? {
            let req = read(&path.join("request"), keys)?;
            if !seen.insert(req.id) {
                return Err(INVALID.into());
            }
            if path.join("response").try_exists().map_err(|_| INVALID)? {
                let answer = read(&path.join("response"), keys)?;
                let v = authenticate(keys, pin, subject, profile, &req, &answer)?;
                if retryable(&v) && n < RETRIES {
                    path = root.join(format!("retry-{}", n + 1));
                    continue;
                }
            }
        } else if path.join("response").try_exists().map_err(|_| INVALID)? {
            return Err(INVALID.into());
        }
        for later in n + 1..=RETRIES {
            if root
                .join(format!("retry-{later}"))
                .try_exists()
                .map_err(|_| INVALID)?
            {
                return Err(INVALID.into());
            }
        }
        return Ok((path, n));
    }
    Err(INVALID.into())
}

pub(crate) struct Ticket {
    pub pass: Pass,
    pub signature: Option<String>,
    turn: Option<String>,
    amount: u64,
    subject: Subject,
    profile: Profile,
    inventory: Inventory,
}
impl Ticket {
    pub fn recheck(&self, home: &MaxplayerHome, keys: &Keys) -> Result<(), String> {
        let pin = enrollment::load(home, &self.subject.offer)?.ok_or(INVALID)?;
        let (root, _) = current(home, keys, &pin, &self.subject, self.profile)?;
        let req = read(&root.join("request"), keys)?;
        let event = read(&root.join("response"), keys)?;
        if event.id.to_hex() != self.pass.event_id {
            return Err(INVALID.into());
        }
        let v = authenticate(keys, &pin, &self.subject, self.profile, &req, &event)?;
        let accept = self
            .pass
            .accepted_unsafe_ppm
            .map(|_| self.pass.event_id.as_str());
        if let Some(sig) = &self.signature {
            super::confirmation::verify(
                &pin,
                &v,
                &self.pass.event_id,
                self.turn.as_deref(),
                self.amount,
                sig,
            )?;
        }
        decision(
            &v,
            &self.inventory,
            &self.pass.event_id,
            &pin,
            accept,
            self.signature.is_some(),
            Timestamp::now().as_secs(),
        )?;
        Ok(())
    }
}

async fn exchange(
    client: &Client,
    keys: &Keys,
    pin: &Pin,
    subject: &Subject,
    profile: Profile,
    req: &Event,
    attempt: &Path,
) -> Result<Event, String> {
    let reviewer = PublicKey::from_hex(&pin.reviewer).map_err(|_| INVALID)?;
    let ack = attempt.join("published");
    // After an ambiguous send reuse the exact signed inner request, not a
    // fresh scan. Once acknowledged, reconnects are lookup-only.
    if !ack.try_exists().map_err(|_| INVALID)? {
        let outer = if pin.private {
            private::wrap(keys, reviewer, req)
                .await
                .map_err(|_| INVALID)?
        } else {
            req.clone()
        };
        let out = client
            .send_event_to([pin.relay.as_str()], &outer)
            .await
            .map_err(|_| PENDING)?;
        wire::request_refused(&out).map_err(|_| PENDING)?;
        enrollment::create_once(&ack, req.id.to_hex().as_bytes()).map_err(|_| INVALID)?;
    }
    let mut lookup = subject.clone();
    lookup.event = req.id.to_hex();
    loop {
        let events = if pin.private {
            let transport = private::Transport {
                client,
                relay: &pin.relay,
                identity: private::Identity::Buyer(keys),
                draft: &|_| Err(INVALID.into()),
                reviewer,
            };
            transport.fetch(&lookup, &reviewer).await
        } else {
            wire::RelayTransport {
                client,
                relay: &pin.relay,
            }
            .fetch(&lookup, &reviewer)
            .await
        }
        .map_err(|_| PENDING)?;
        let mut answer: Option<Event> = None;
        for event in events {
            authenticate(keys, pin, subject, profile, req, &event)?;
            if answer.as_ref().is_some_and(|old| old.id != event.id) {
                return Err(INVALID.into());
            }
            answer = Some(event);
        }
        if let Some(event) = answer {
            return Ok(event);
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

pub(crate) async fn check(
    home: &MaxplayerHome,
    keys: &Keys,
    pin: &Pin,
    subject: &Subject,
    offer: &OfferView,
    result: &ResultView,
    accept: Option<&str>,
) -> Result<Ticket, String> {
    super::confirmation::report(
        json!({"status":"incomplete","prompt":"not_run","reason":"invalid_evidence","next_action":"hold"}),
    );
    subject.validate()?;
    if offer.author_pubkey != keys.public_key().to_hex()
        || offer.event_id != pin.job
        || subject.offer != pin.job
        || subject.event != result.result_id
        || subject.commit != result.commit_oid
    {
        return Err(INVALID.into());
    }
    let profile = if pin.review.enabled(subject.kind, &result.seller_pubkey)? {
        Profile::Both
    } else {
        Profile::Only
    };
    let evidence = result.private_evidence.as_ref().ok_or(INVALID)?;
    if private::is_private(&evidence.offer) != pin.private
        || evidence.offer.id.to_hex() != pin.job
        || evidence.result.id.to_hex() != subject.event
        || evidence.result.pubkey.to_hex() != result.seller_pubkey
    {
        return Err(INVALID.into());
    }
    let policy = crate::private_content::runtime::Policy::for_evidence(home, evidence)
        .map_err(|_| INVALID)?;
    if pin.private && policy.service != pin.reviewer {
        return Err(INVALID.into());
    }
    evidence
        .validate(&keys.public_key().to_hex(), &policy)
        .map_err(|_| INVALID)?;
    let deadline = Instant::now() + Duration::from_secs(pin.review.timeout_seconds);
    let (event, v) = loop {
        let (path, n) = current(home, keys, pin, subject, profile)?;
        if n > 0 && !path.join("request").try_exists().map_err(|_| INVALID)? {
            if accept.is_some() {
                return Err(INVALID.into());
            }
            let wait = Duration::from_millis(250 << n);
            if Instant::now() + wait >= deadline {
                return Err(PENDING.into());
            }
            tokio::time::sleep(wait).await;
        }
        let request_file = path.join("request");
        let response_file = path.join("response");
        let send = !request_file.try_exists().map_err(|_| INVALID)?;
        if send {
            if response_file.try_exists().map_err(|_| INVALID)? {
                return Err(INVALID.into());
            }
            let mut draft = if pin.private {
                private::Request {
                    subject: subject.clone(),
                    offer: evidence.offer.clone(),
                    task_envelope: evidence.task_envelope.clone(),
                    delivery: Some(evidence.clone()),
                    followup: None,
                }
                .draft(&pin.reviewer)
            } else {
                super::request_draft(subject, &pin.reviewer)
            }
            .map_err(|_| INVALID)?;
            profile.apply(&mut draft)?;
            let request = crate::gateway::nostr::event_builder(&draft)
                .map_err(|_| INVALID)?
                .sign_with_keys(keys)
                .map_err(|_| INVALID)?;
            write(&request_file, keys, &request)?;
        }
        let req = read(&request_file, keys)?;
        if req.pubkey != keys.public_key()
            || private::is_private(&req) != pin.private
            || Profile::from_request(&req) != Some(profile)
            || crate::reviewer::validate_request_content(
                &req,
                &PublicKey::from_hex(&pin.reviewer).map_err(|_| INVALID)?,
            )
            .map_err(|_| INVALID)?
                != *subject
        {
            return Err(INVALID.into());
        }
        let event = if response_file.try_exists().map_err(|_| INVALID)? {
            read(&response_file, keys)?
        } else {
            super::confirmation::report(
                json!({"status":"pending","prompt":"not_run","next_action":"check_again"}),
            );
            let client = crate::relay_transport::client(keys.clone());
            client.automatic_authentication(true);
            client.add_relay(&pin.relay).await.map_err(|_| PENDING)?;
            client.connect().await;
            let answer = timeout_at(
                deadline,
                exchange(&client, keys, pin, subject, profile, &req, &path),
            )
            .await;
            client.disconnect().await;
            let event = answer.map_err(|_| PENDING)??;
            write(&response_file, keys, &event)?;
            event
        };
        let v = authenticate(keys, pin, subject, profile, &req, &event)?;
        if n == RETRIES || !retryable(&v) {
            break (event, v);
        }
    };
    let id = event.id.to_hex();
    super::confirmation::report(summary(&v, &id, pin.review.reject_at_or_above_ppm)?);
    match v.malware {
        ResultStatus::Detected => return Err(BLOCK.into()),
        ResultStatus::Incomplete { ref reason } => {
            return Err(format!(
                "review: malware incomplete ({reason:?}); delivery held; no override"
            ));
        }
        _ => (),
    }
    super::confirmation::report(
        json!({"status":"incomplete","reason":"invalid_evidence","prompt":"not_run","next_action":"hold"}),
    );
    let inventory =
        crate::reviewer::malware::buyer_inventory(home, keys, subject, offer, result, deadline)
            .await
            .map_err(|_| INVALID)?;
    v.check_inventory(&inventory, Timestamp::now().as_secs())
        .map_err(|_| INVALID)?;
    super::confirmation::report(summary(&v, &id, pin.review.reject_at_or_above_ppm)?);
    let turn = result.session.reply.clone();
    let amount = offer.amount_sats;
    let signature = super::confirmation::authorize(home, pin, &v, &id, turn.as_deref(), amount)?;
    let pass = decision(
        &v,
        &inventory,
        &event.id.to_hex(),
        pin,
        accept,
        signature.is_some(),
        Timestamp::now().as_secs(),
    )?;
    Ok(Ticket {
        pass,
        signature,
        turn,
        amount,
        subject: subject.clone(),
        profile,
        inventory,
    })
}

pub(crate) async fn prepay(
    home: &MaxplayerHome,
    request: &crate::authorize_pay::AuthorizePayRequest,
) -> Result<(), String> {
    use crate::job_lifecycle::{authorize_request_from_bind, load_accepted_bind};
    // Non-event identifiers cannot have been enrolled (legacy explicit pay).
    if !super::hex_id(&request.job_id) {
        return Ok(());
    }
    let home = home.clone();
    let request = request.clone();
    tokio::task::spawn_blocking(move || {
        let Some(pin) = enrollment::load(&home, &request.job_id)? else {
            return Ok(());
        };
        let key = request.payment_id.as_ref().unwrap_or(&request.job_id);
        if !super::hex_id(key) {
            return Err(INVALID.into());
        }
        let bind = load_accepted_bind(&home, key)
            .map_err(|_| INVALID)?
            .ok_or(INVALID)?;
        let bound = authorize_request_from_bind(&bind, bind.amount_sats, bind.commit_oid.clone())
            .map_err(|_| INVALID)?;
        if bound != request {
            return Err(INVALID.into());
        }
        verify_release(&home, &bind, &pin)
    })
    .await
    .map_err(|_| INVALID)?
}

pub(crate) async fn release_async(
    home: &MaxplayerHome,
    bind: &crate::job_lifecycle::AcceptedBind,
) -> Result<(), String> {
    let home = home.clone();
    let bind = bind.clone();
    tokio::task::spawn_blocking(move || release(&home, &bind))
        .await
        .map_err(|_| INVALID)?
}

/// Recheck the signed inventory against the local bytes, not the remote tip.
/// An accepted result is not a new acceptance: verify generation freshness at
/// scan time, never restart a review or reopen a payment on retrieval.
pub(crate) fn release(
    home: &MaxplayerHome,
    bind: &crate::job_lifecycle::AcceptedBind,
) -> Result<(), String> {
    if !super::hex_id(&bind.job_id) {
        return Err(INVALID.into());
    }
    let Some(pin) = enrollment::load(home, &bind.job_id)? else {
        if bind.unscanned_signature.is_some() {
            return Err(INVALID.into());
        }
        return Ok(());
    };
    verify_release(home, bind, &pin)
}
fn verify_release(
    home: &MaxplayerHome,
    bind: &crate::job_lifecycle::AcceptedBind,
    pin: &Pin,
) -> Result<(), String> {
    let inline = crate::collect::bind_is_inline(bind);
    let s = Subject {
        offer: bind.job_id.clone(),
        event: bind.result_id.clone(),
        kind: crate::kinds::JOB_RESULT_KIND,
        commit: (!inline).then(|| bind.commit_oid.clone()),
    };
    s.validate()?;
    let keys = Keys::parse(&crate::home::read_secret_key_hex(home).map_err(|_| INVALID)?)
        .map_err(|_| INVALID)?;
    let profile = if pin.review.enabled(s.kind, &bind.seller_pubkey)? {
        Profile::Both
    } else {
        Profile::Only
    };
    let (root, _) = current(home, &keys, pin, &s, profile)?;
    let req = read(&root.join("request"), &keys)?;
    let event = read(&root.join("response"), &keys)?;
    let v = authenticate(&keys, pin, &s, profile, &req, &event)?;
    let evidence: Value = serde_json::from_slice(
        &std::fs::read(home.root.join("reviews").join(format!("{}.json", s.event)))
            .map_err(|_| INVALID)?,
    )
    .map_err(|_| INVALID)?;
    if evidence["subject"] != json!(s) || evidence["review_event"] != event.id.to_hex() {
        return Err(INVALID.into());
    }
    let turn = bind.followup_id.as_deref();
    match (&v.malware, &bind.unscanned_signature) {
        (ResultStatus::Clean { .. }, None) => (),
        (ResultStatus::Unscanned { .. }, Some(sig)) => {
            super::confirmation::verify(pin, &v, &event.id.to_hex(), turn, bind.amount_sats, sig)?
        }
        _ => return Err(INVALID.into()),
    }
    let inventory = if inline {
        Inventory::inline(&s, turn, bind.inline_answer.as_deref().ok_or(INVALID)?)
    } else {
        let repo = git2::Repository::open_bare(crate::collect::delivery_store_path(home))
            .map_err(|_| INVALID)?;
        let inputs = crate::reviewer::malware::buyer_inputs(home, bind.private_evidence.as_ref())
            .map_err(|_| INVALID)?;
        Inventory::git(
            &repo,
            &s,
            turn,
            bind.contribution.as_ref().map(|c| c.base_oid.as_str()),
            &inputs,
            std::time::Instant::now() + Duration::from_secs(30),
        )
    }
    .map_err(|_| INVALID)?;
    let at = v.proof.as_ref().ok_or(INVALID)?.scanned_at;
    v.check_inventory(&inventory, at).map_err(|_| INVALID)?;
    Ok(())
}

use serde_json::{Value, json};

// Display only the reviewer's signed summary. No paths, samples, raw errors,
// probabilities, or inferred acceptance. Only check() can authorize settlement.
fn summary(v: &Verdict, id: &str, threshold: u32) -> Result<Value, String> {
    let mut out = json!({"verdict_id":id,"prompt":"not_run","scanned":null,"total":null});
    let (status, action) = match &v.malware {
        ResultStatus::Detected => ("detected", "block"),
        ResultStatus::Incomplete { reason } => {
            out["reason"] = json!(reason);
            ("incomplete", "hold")
        }
        ResultStatus::Clean { coverage } | ResultStatus::Unscanned { coverage } => {
            let proof = v.proof.as_ref().ok_or(INVALID)?;
            let gap = matches!(v.malware, ResultStatus::Unscanned { .. });
            let n = coverage.bytes().filter(|&c| c == b'0').count();
            if proof.files != coverage.len()
                || proof.files > crate::reviewer::malware::MAX_PATHS
                || !coverage.bytes().all(|c| matches!(c, b'0'..=b'3'))
                || gap != (n != proof.files)
            {
                return Err(INVALID.into());
            }
            let prompt = match (&v.prompt, v.profile) {
                (None, Profile::Only) => "skipped",
                (Some(p), Profile::Both)
                    if (0.0..=1.0).contains(&p.unsafe_probability) && (!gap || p.partial) =>
                {
                    if p.partial {
                        "partial"
                    } else if p.unsafe_probability >= threshold as f64 / 1e6 {
                        "held"
                    } else {
                        "passed"
                    }
                }
                _ => return Err(INVALID.into()),
            };
            out["scanned"] = json!(n);
            out["total"] = json!(proof.files);
            out["prompt"] = json!(prompt);
            if gap {
                let reasons: Vec<_> = [
                    ('1', "unsupported_format"),
                    ('2', "scan_size_limit"),
                    ('3', "scan_timeout"),
                ]
                .into_iter()
                .filter_map(|(c, r)| coverage.contains(c).then_some(r))
                .collect();
                out["reasons"] = json!(reasons);
                ("unscanned", "hold")
            } else if matches!(prompt, "partial" | "held") {
                ("clean", "check_prompt_hold")
            } else {
                ("clean", "check_settlement")
            }
        }
    };
    out["status"] = json!(status);
    out["next_action"] = json!(action);
    Ok(out)
}

pub(crate) fn status(home: &MaxplayerHome, s: &Subject) -> Value {
    fn get(home: &MaxplayerHome, s: &Subject) -> Result<Value, String> {
        s.validate()?;
        let pin = enrollment::load(home, &s.offer)?.ok_or(INVALID)?;
        let keys = Keys::parse(&crate::home::read_secret_key_hex(home).map_err(|_| INVALID)?)
            .map_err(|_| INVALID)?;
        let original = dir(home, s);
        let pending = json!({"status":"pending","next_action":"check_again","prompt":"not_run"});
        if !original.join("request").try_exists().map_err(|_| INVALID)? {
            return Ok(pending);
        }
        let first = read(&original.join("request"), &keys)?;
        let profile = Profile::from_request(&first).ok_or(INVALID)?;
        let (root, _) = current(home, &keys, &pin, s, profile)?;
        if !root.join("response").try_exists().map_err(|_| INVALID)? {
            return Ok(pending);
        }
        let req = read(&root.join("request"), &keys)?;
        let event = read(&root.join("response"), &keys)?;
        let v = authenticate(&keys, &pin, s, profile, &req, &event)?;
        summary(&v, &event.id.to_hex(), pin.review.reject_at_or_above_ppm)
    }
    get(home,s).unwrap_or_else(|_|json!({"status":"incomplete","reason":"invalid_evidence","next_action":"hold","prompt":"not_run"}))
}

// One blocking task and one signed status per result, shared by redaction
// and structured output. A failed task must not enter the legacy path.
pub(crate) async fn snapshot(
    home: &MaxplayerHome,
    view: &crate::job_lifecycle::JobView,
) -> Option<Value> {
    let home = home.clone();
    let job = view.job_id.clone();
    let subjects: Vec<_> = view
        .results
        .iter()
        .map(|r| Subject {
            offer: job.clone(),
            event: r.result_id.clone(),
            kind: crate::kinds::JOB_RESULT_KIND,
            commit: r.commit_oid.clone(),
        })
        .collect();
    tokio::task::spawn_blocking(move || {
        if matches!(enrollment::load(&home, &job), Ok(None))
            && !enrollment::pending_adoption(&home, &job)
        {
            return None;
        }
        Some(Value::Object(
            subjects
                .into_iter()
                .map(|s| {
                    let info = status(&home, &s);
                    (s.event, info)
                })
                .collect(),
        ))
    })
    .await
    .unwrap_or_else(|_| Some(json!({})))
}

pub(crate) fn held_status(info: &Value) -> String {
    match info["status"].as_str() {
        Some("pending") => PENDING.into(),
        Some("detected") => BLOCK.into(),
        Some("clean") => format!(
            "review: malware clean; verdict {}; check prompt and settlement status for release",
            info["verdict_id"].as_str().unwrap_or_default()
        ),
        Some("unscanned") => format!(
            "review: malware unscanned; {}/{} files scanned; delivery held pending trusted human confirmation",
            info["scanned"], info["total"]
        ),
        _ => INVALID.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::review::{
        ReviewConfig,
        scan::{Generation, Prompt, Proof, Reason},
    };

    #[tokio::test]
    async fn protected_unscanned_recovery_rechecks_signature_and_manifest() {
        use crate::review::confirmation;
        use ring::signature::{Ed25519KeyPair, KeyPair};
        let temp = tempfile::tempdir().unwrap();
        let mut home = crate::home::bootstrap(temp.path()).unwrap();
        let buyer = Keys::parse(&crate::home::read_secret_key_hex(&home).unwrap()).unwrap();
        let reviewer = Keys::generate();
        let operator = Ed25519KeyPair::from_seed_unchecked(&[20; 32]).unwrap();
        home.config.review.require_delivery_malware = true;
        home.config.review.buyer_delivery = false;
        home.config.review.unscanned_operator_ed25519 = Some(hex::encode(operator.public_key()));
        home.config.review.reviewers.insert(
            home.config.relay_url.clone(),
            reviewer.public_key().to_hex(),
        );
        for (turn, amount) in [(None, 0), (Some("33".repeat(32)), 12)] {
            let s = Subject {
                offer: "12".repeat(32),
                event: Keys::generate().public_key().to_hex(),
                kind: crate::kinds::JOB_RESULT_KIND,
                commit: None,
            };
            enrollment::enroll(&home, &s.offer, false).unwrap();
            let pin = enrollment::load(&home, &s.offer).unwrap().unwrap();
            let mut draft = super::super::request_draft(&s, &pin.reviewer).unwrap();
            Profile::Only.apply(&mut draft).unwrap();
            let req = crate::gateway::nostr::event_builder(&draft)
                .unwrap()
                .sign_with_keys(&buyer)
                .unwrap();
            let answer = "PK\x03\x04unsupported";
            let inv = Inventory::inline(&s, turn.as_deref(), answer).unwrap();
            let now = Timestamp::now().as_secs();
            let mut v = Verdict::blocked(&req, &s, Profile::Only, "scanner_disabled");
            v.proof = Some(Proof {
                generation: Generation {
                    engine: "1.4.7".into(),
                    definitions: 1,
                    database_at: now - 60,
                    checked_at: now - 5,
                },
                scanned_at: now,
                manifest: inv.digest().into(),
                files: 1,
                bytes: inv.bytes(),
            });
            v.malware = ResultStatus::Unscanned {
                coverage: "1".into(),
            };
            let event = v.sign(&reviewer, &req).unwrap();
            let id = event.id.to_hex();
            let root = dir(&home, &s);
            write(&root.join("request"), &buyer, &req).unwrap();
            write(&root.join("response"), &buyer, &event).unwrap();
            assert!(decision(&v, &inv, &id, &pin, None, false, now).is_err());
            let auth = || confirmation::authorize(&home, &pin, &v, &id, turn.as_deref(), amount);
            assert!(auth().unwrap().is_none());
            let approvals = home.root.join("delivery-scans/approvals");
            let msg = std::fs::read(approvals.join(format!("{id}.txt"))).unwrap();
            let path = approvals.join(format!("{id}.sig"));
            std::fs::write(&path, operator.sign(&msg).as_ref()).unwrap();
            let ctx = || confirmation::Context {
                job: s.offer.clone(),
                turn: turn.clone(),
                selected: Some(id.clone()),
                status: Default::default(),
            };
            let signature = confirmation::scope(ctx(), async { auth() })
                .await
                .0
                .unwrap()
                .unwrap();
            let pass = decision(&v, &inv, &id, &pin, None, true, now).unwrap();
            assert!(decision(&v, &inv, &id, &pin, None, true, now + 901).is_err());
            let t = Ticket {
                pass,
                signature: Some(signature.clone()),
                turn: turn.clone(),
                amount,
                subject: s.clone(),
                profile: Profile::Only,
                inventory: inv,
            };
            t.recheck(&home, &buyer).unwrap();
            super::super::record_pass(&home, &s, &id, None).unwrap();
            let bind: crate::job_lifecycle::AcceptedBind = serde_json::from_value(json!({
                "job_id":s.offer,"result_id":s.event,"claim_id":"ab".repeat(32),
                "seller_pubkey":"aa".repeat(32),"delivery_kind":"inline","inline_answer":answer,
                "repo":"","branch":"","commit_oid":"00".repeat(32),"job_hash":"33".repeat(32),
                "amount_sats":amount,"accept_event_id":"","accepted_at":0,"followup_id":turn,
                "unscanned_signature":signature
            }))
            .unwrap();
            let key = turn.as_ref().unwrap_or(&s.offer);
            crate::job_lifecycle::write_accepted_bind(&home, &bind).unwrap();
            std::fs::remove_file(&path).unwrap();
            let mut saved = crate::job_lifecycle::load_accepted_bind(&home, key)
                .unwrap()
                .unwrap();
            release(&home, &saved).unwrap();
            assert!(
                confirmation::scope(ctx(), async {
                    confirmation::require_new(&home, &s.offer, turn.as_deref())
                })
                .await
                .0
                .is_err()
            );
            assert_eq!(status(&home, &s)["status"], "unscanned");
            saved.amount_sats += 1;
            assert!(release(&home, &saved).is_err());
            saved.amount_sats -= 1;
            saved.unscanned_signature = None;
            assert!(release(&home, &saved).is_err());
            std::fs::create_dir_all(root.join("retry-1")).unwrap();
            assert!(release(&home, &bind).is_err());
        }
    }

    #[test]
    fn prompt_acceptance_cannot_override_malware_or_stale_proof() {
        let pin = Pin {
            job: "11".repeat(32),
            relay: "wss://relay.invalid".into(),
            reviewer: "22".repeat(32),
            review: ReviewConfig {
                require_delivery_malware: true,
                ..Default::default()
            },
            private: false,
        };
        let subject = Subject {
            kind: crate::kinds::JOB_RESULT_KIND,
            offer: pin.job.clone(),
            event: "33".repeat(32),
            commit: None,
        };
        let inv = Inventory::inline(&subject, None, "answer").unwrap();
        let id = "44".repeat(32);
        let mut v = Verdict {
            schema: "delivery-scan/1".into(),
            request: "55".repeat(32),
            buyer: "66".repeat(32),
            subject,
            profile: Profile::Both,
            malware: ResultStatus::Clean {
                coverage: "0".into(),
            },
            proof: Some(Proof {
                generation: Generation {
                    engine: "1.5.5".into(),
                    definitions: 1,
                    database_at: 997,
                    checked_at: 999,
                },
                scanned_at: 1000,
                manifest: inv.digest().into(),
                files: 1,
                bytes: inv.bytes(),
            }),
            prompt: Some(Prompt {
                partial: false,
                unsafe_probability: 0.9,
            }),
        };
        assert!(decision(&v, &inv, &id, &pin, None, false, 1000).is_err());
        assert!(decision(&v, &inv, &id, &pin, Some(&id), false, 1000).is_ok());
        assert!(decision(&v, &inv, &id, &pin, Some(&id), false, 1901).is_err());
        v.prompt = Some(Prompt {
            partial: true,
            unsafe_probability: 0.0,
        });
        v.malware = ResultStatus::Unscanned {
            coverage: "3".into(),
        };
        let info = summary(&v, &id, 500000).unwrap();
        assert_eq!(info["status"], "unscanned");
        assert_eq!(info["reasons"], json!(["scan_timeout"]));
        assert_eq!(info["scanned"], 0);
        assert_eq!(info["prompt"], "partial");
        assert_eq!(info["next_action"], "hold");
        assert!(!info.to_string().contains(inv.digest()));
        v.malware = ResultStatus::Clean {
            coverage: "3".into(),
        };
        assert!(summary(&v, &id, 500000).is_err());
        for status in [
            ResultStatus::Unscanned {
                coverage: "3".into(),
            },
            ResultStatus::Detected,
            ResultStatus::Incomplete {
                reason: Reason::Unavailable,
            },
            ResultStatus::Clean {
                coverage: "".into(),
            },
        ] {
            v.malware = status;
            assert!(decision(&v, &inv, &id, &pin, Some(&id), false, 1000).is_err());
        }
    }
}
