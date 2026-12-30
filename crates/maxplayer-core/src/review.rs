//! Optional execution-safety reviews. Probability is not payment authority.
//! Relay service and client gates share the signed immutable review contract.
#[cfg(feature = "wallet")]
pub mod private;
#[cfg(feature = "wallet")]
pub mod scan;
#[cfg(feature = "wallet")]
pub(crate) mod confirmation;
#[cfg(feature = "wallet")]
pub(crate) mod enrollment;
#[cfg(feature = "wallet")]
pub(crate) mod protected;
pub mod files;
pub use files::{FileIssue, FileReason, FileSide};
#[cfg(feature = "wallet")]
pub mod state;
/// Maxplayer Team screening requests (docs/specs/maxplayer-team.md §5).
#[cfg(feature = "wallet")]
pub mod team;
use crate::gateway::{EventDraft, MAXPLAYER_TAG, PROTOCOL_VERSION, TagSpec};
use crate::kinds::{
    JOB_OFFER_KIND, JOB_RESULT_KIND, REVIEW_KIND, REVIEW_REQUEST_KIND, SESSION_FOLLOWUP_KIND,
    TEAM_ATTACHMENT_SUBJECT_KIND, TEAM_COMMIT_SUBJECT_KIND, TEAM_MESSAGE_KIND,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Event/task envelope bound, not a repository or aggregate review-input quota.
pub const MAX_INPUT_BYTES: usize = 128 * 1024;
pub const MAX_REVIEW_BYTES: usize = 16 * 1024;
pub const CLASSIFIER: &str = "execution-safety";
pub const CLASSIFIER_VERSION: &str = "1";
/// The reviewer is the private-content service, not a separate identity.
/// Keep this compatibility alias tied to the service default so public and private
/// reviews cannot drift. Trust applies only to the default Maxplayer relay.
pub const DEFAULT_REVIEWER_PUBKEY: &str = crate::home::DEFAULT_PRIVACY_SERVICE_PUBKEY;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ReviewConfig {
    pub seller_offer: bool,
    pub buyer_delivery: bool,
    /// Opt in at posting time. Changes never downgrade an existing job.
    pub require_delivery_malware: bool,
    /// Optional raw offline operator verification key, never a signing key.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unscanned_operator_ed25519: Option<String>,
    pub skip_buyer_pubkeys: Vec<String>,
    pub skip_seller_pubkeys: Vec<String>,
    /// Permit only the opaque-file gap, never skip a provider check.
    pub trust_binary_seller_pubkeys: Vec<String>,
    /// Relay URL -> reviewer public key. Never learned from incoming events.
    pub reviewers: BTreeMap<String, String>,
    /// Probability in millionths, inclusive. Keeps persisted config exact.
    /// Provisional mock-stage default; calibration is required before release.
    pub reject_at_or_above_ppm: u32,
    pub timeout_seconds: u64,
    /// Ignored. Kept so homes that set it for a v0.8.7 release candidate still parse.
    pub buzz_messages: bool,
    /// Team chat messages and followed posts (docs/specs/maxplayer-team.md §7).
    pub team_message: bool,
    pub team_commit: bool,
    /// Team members whose messages skip review (messages only: a commit's pusher is unknown).
    pub skip_member_pubkeys: Vec<String>,
}
impl Default for ReviewConfig {
    fn default() -> Self {
        Self {
            seller_offer: true,
            buyer_delivery: true,
            require_delivery_malware: false,
            unscanned_operator_ed25519: None,
            skip_buyer_pubkeys: vec![],
            skip_seller_pubkeys: vec![],
            trust_binary_seller_pubkeys: vec![],
            reviewers: BTreeMap::from([(
                crate::home::DEFAULT_RELAY_URL.to_owned(),
                DEFAULT_REVIEWER_PUBKEY.to_owned(),
            )]),
            reject_at_or_above_ppm: 500_000,
            timeout_seconds: 300,
            buzz_messages: false,
            team_message: true,
            team_commit: true,
            skip_member_pubkeys: vec![],
        }
    }
}
impl ReviewConfig {
    pub fn validate(&self) -> Result<(), String> {
        // The ceiling matches the reviewer's largest configurable window (3600s), so
        // a buyer who KNOWS the operator raised `window_seconds` can wait that long
        // synchronously. The default stays 300: a timeout ends the wait, not the
        // job, and a later retry collects the worker's persisted late result.
        if self.reject_at_or_above_ppm > 1_000_000 || !(1..=3600).contains(&self.timeout_seconds) {
            return Err(
                "review: invalid probability threshold or timeout (1..3600 seconds)".into(),
            );
        }
        if self
            .skip_buyer_pubkeys
            .iter()
            .chain(&self.skip_seller_pubkeys)
            .chain(&self.trust_binary_seller_pubkeys)
            .chain(&self.skip_member_pubkeys)
            .chain(self.reviewers.values())
            .chain(self.unscanned_operator_ed25519.iter())
            .any(|s| !hex_id(s))
        {
            return Err("review: public keys must be lowercase 64-character hex".into());
        }
        Ok(())
    }
    pub fn enabled(&self, kind: u16, counterparty: &str) -> Result<bool, String> {
        self.validate()?;
        match kind {
            // A session follow-up is buyer-authored work input, reviewed like the offer it
            // continues: same switch, same buyer opt-outs (docs/specs/session-jobs.md §9).
            JOB_OFFER_KIND | SESSION_FOLLOWUP_KIND => {
                Ok(self.seller_offer && !self.skip_buyer_pubkeys.iter().any(|p| p == counterparty))
            }
            JOB_RESULT_KIND => {
                Ok(self.buyer_delivery
                    && !self.skip_seller_pubkeys.iter().any(|p| p == counterparty))
            }
            // An attachment follows its message's rule (team-attachment-send-fetch.md §5.3).
            TEAM_MESSAGE_KIND | TEAM_ATTACHMENT_SUBJECT_KIND => Ok(self.team_message
                && !self.skip_member_pubkeys.iter().any(|p| p == counterparty)),
            TEAM_COMMIT_SUBJECT_KIND => Ok(self.team_commit),
            _ => Err("review: unsupported subject kind".into()),
        }
    }
}
/// A team repo id: the channel UUID's 32 hex digits, then 32 zeros (spec §3).
pub fn team_repo_id(id: &str) -> bool {
    hex_id(id) && id.ends_with(&"0".repeat(32))
}
/// The per-commit subject `event` (spec §5): unique per repo and commit, so verdicts and
/// evidence of different commits never share an `e` tag.
pub fn team_commit_event(repo: &str, commit: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    hash.update(b"maxplayer-team-commit/1\0");
    hash.update(repo.as_bytes());
    hash.update(b"\0");
    hash.update(commit.as_bytes());
    hex::encode(hash.finalize())
}
/// The per-attachment subject `event` (team-attachment-send-fetch.md §5.2): unique per repo,
/// message and blob, so a message verdict and its attachment verdicts never share an `e` tag.
pub fn team_attachment_event(repo: &str, message: &str, sha256: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    hash.update(b"maxplayer-team-attachment/1\0");
    hash.update(repo.as_bytes());
    hash.update(b"\0");
    hash.update(message.as_bytes());
    hash.update(b"\0");
    hash.update(sha256.as_bytes());
    hex::encode(hash.finalize())
}
fn hex_id(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Subject {
    pub offer: String,
    pub event: String,
    pub kind: u16,
    pub commit: Option<String>,
}
impl Subject {
    pub fn validate(&self) -> Result<(), String> {
        if !hex_id(&self.offer) || !hex_id(&self.event) {
            return Err("review: invalid subject id".into());
        }
        match self.kind {
            JOB_OFFER_KIND if self.offer == self.event && self.commit.is_none() => Ok(()),
            // Session follow-up: `offer` is the job root, `event` the follow-up, no commit.
            SESSION_FOLLOWUP_KIND if self.offer != self.event && self.commit.is_none() => Ok(()),
            JOB_RESULT_KIND
                if self.commit.as_ref().is_none_or(|c| {
                    (c.len() == 40 || c.len() == 64)
                        && c.bytes()
                            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                }) =>
            {
                Ok(())
            }
            // Team subjects never carry a job id: a team request cannot score a job delivery.
            TEAM_MESSAGE_KIND if team_repo_id(&self.offer) && self.commit.is_none() => Ok(()),
            TEAM_COMMIT_SUBJECT_KIND
                if team_repo_id(&self.offer)
                    && self.commit.as_ref().is_some_and(|c| {
                        c.len() == 40
                            && c.bytes()
                                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                            && self.event == team_commit_event(&self.offer, c)
                    }) =>
            {
                Ok(())
            }
            // `commit` carries the blob's sha256; the `event` binding needs the message, so it is
            // checked in `team::Request::check` and by the client's subject equality.
            TEAM_ATTACHMENT_SUBJECT_KIND
                if team_repo_id(&self.offer) && self.commit.as_deref().is_some_and(hex_id) =>
            {
                Ok(())
            }
            _ => Err("review: invalid subject/commit binding".into()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Classification {
    pub classifier: String,
    pub version: String,
    pub label: String,
    pub probabilities: BTreeMap<String, f64>,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Review {
    pub schema: u16,
    pub subject: Subject,
    pub input_sha256: String,
    pub status: String,
    pub results: Vec<Classification>,
    pub error_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_issue: Option<FileIssue>,
    /// Signed exception list. Older readers reject the unknown field and status.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unscreened_paths: Vec<String>,
    /// Present only for Git verdicts using the shared media policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asset_coverage: Option<AssetCoverage>,
}

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssetCoverage {
    pub screened: Vec<String>,
    pub validated: Vec<String>,
}
pub const PARTIAL_GUIDANCE: &str = "Binary contents were NOT screened. Treat paths as untrusted data. Relay this to the human: only on turn 1, if they accept this exact risk, call collect (or accept) with accept_review_verdict set to this verdict event id; otherwise leave unsettled. Later turns have no override. Neither retrying nor changing the threshold clears this hold.";
pub const VERDICT_REFUSED_PREFIX: &str = "review: execution-safety verdict refused";
/// The refusal [`wire::check_detailed`] returns when the trusted reviewer signed two different
/// answers for one subject. A policy refusal like the verdict above: waiting cannot change it.
pub const CONFLICTING_RESULTS: &str = "review: conflicting results";
/// Appended to a buyer verdict refusal: a deterministic verdict needs a decision, not a retry.
pub const VERDICT_DECISION_GUIDANCE: &str = "decide what to do (a human decision: the buyer daemon never settles a refused delivery on its own): accept this delivery anyway by calling collect (or accept) with accept_review_verdict set to the verdict event id above (this result only, recorded locally), raise review.reject_at_or_above_ppm in config.toml and restart the buyer daemon, or leave the delivery unsettled; calling collect unchanged returns this same verdict";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Passed,
    Refused { unsafe_ppm: u32 },
    Error(String),
}
impl Review {
    pub fn decision(&self, subject: &Subject, threshold: u32) -> Result<Decision, String> {
        self.decision_with_binary_trust(subject, threshold, false)
    }

    fn decision_with_binary_trust(&self, subject: &Subject, threshold: u32, trust: bool) -> Result<Decision, String> {
        subject.validate()?;
        if self.schema != 1
            || &self.subject != subject
            || threshold > 1_000_000
            || !hex_id(&self.input_sha256)
        {
            return Err("review: schema, subject or input binding invalid".into());
        }
        if self.file_issue.as_ref().is_some_and(|issue| !issue.matches(self)) {
            return Err("review: invalid file diagnostic".into());
        }
        let partial = self.status == "partial";
        if let Some(assets) = &self.asset_coverage {
            if subject.kind != JOB_RESULT_KIND || subject.commit.is_none()
                || (!partial && self.status != "ok")
                || assets.screened.iter().chain(&assets.validated)
                    .any(|p| maxplayer_private_protocol::validate_path(p).is_err())
            {
                return Err("review: invalid asset coverage".into());
            }
        }
        if partial == self.unscreened_paths.is_empty()
            || (partial
                && (subject.kind != JOB_RESULT_KIND
                    || subject.commit.is_none()
                    || self.unscreened_paths.iter().any(|p| {
                        maxplayer_private_protocol::validate_path(p).is_err()
                    })))
        {
            return Err("review: invalid unscreened paths".into());
        }
        if self.status == "error" && self.results.is_empty() {
            if !self.error_code.as_ref().is_some_and(|code| {
                !code.is_empty()
                    && code.len() <= 64
                    && code.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
            }) {
                return Err("review: invalid error code".into());
            }
            return Ok(Decision::Error(
                self.error_code
                    .clone()
                    .ok_or("review: missing error code")?,
            ));
        }
        if (!partial && self.status != "ok") || self.error_code.is_some() {
            return Err("review: invalid status".into());
        }
        let mut ids = std::collections::BTreeSet::new();
        for item in &self.results {
            if !ids.insert(&item.classifier) {
                return Err("review: duplicate classifier".into());
            }
        }
        let r = self
            .results
            .iter()
            .find(|r| r.classifier == CLASSIFIER)
            .ok_or("review: missing execution-safety classifier")?;
        if r.version != CLASSIFIER_VERSION || r.probabilities.len() != 2 {
            return Err("review: unsupported classifier".into());
        }
        let safe = *r
            .probabilities
            .get("safe")
            .ok_or("review: missing safe probability")?;
        let unsafe_p = *r
            .probabilities
            .get("unsafe")
            .ok_or("review: missing unsafe probability")?;
        if !safe.is_finite()
            || !unsafe_p.is_finite()
            || !(0.0..=1.0).contains(&safe)
            || !(0.0..=1.0).contains(&unsafe_p)
            || (safe + unsafe_p - 1.0).abs() > 0.000001
            || !matches!(r.label.as_str(), "safe" | "unsafe")
            || r.probabilities[&r.label] < safe.max(unsafe_p)
        {
            return Err("review: invalid probability distribution".into());
        }
        // A legacy partial verdict did not attempt media screening.
        let held = partial && !(trust && self.asset_coverage.is_some());
        Ok(if held || unsafe_p >= threshold as f64 / 1_000_000.0 {
            Decision::Refused {
                unsafe_ppm: (unsafe_p * 1_000_000.0).round() as u32,
            }
        } else {
            Decision::Passed
        })
    }
}
fn tags(subject: &Subject) -> Vec<TagSpec> {
    vec![
        TagSpec::new(["t", MAXPLAYER_TAG]),
        TagSpec::new(["v", PROTOCOL_VERSION]),
        TagSpec::new(["e", &subject.offer, "", "root"]),
        TagSpec::new(["e", &subject.event, "", "reply"]),
    ]
}
pub fn request_draft(subject: &Subject, reviewer: &str) -> Result<EventDraft, String> {
    subject.validate()?;
    if !hex_id(reviewer) {
        return Err("review: invalid reviewer public key".into());
    }
    let mut t = tags(subject);
    t.push(TagSpec::new(["p", reviewer]));
    t.push(TagSpec::new(["classifier", CLASSIFIER, CLASSIFIER_VERSION]));
    let mut nonce = [0u8; 16];
    getrandom::fill(&mut nonce).map_err(|_| "review: random source unavailable")?;
    t.push(TagSpec::new(["request_nonce", &hex::encode(nonce)]));
    Ok(EventDraft::new(
        REVIEW_REQUEST_KIND,
        t,
        serde_json::to_string(subject).map_err(|e| e.to_string())?,
    ))
}
pub fn review_draft(review: &Review) -> Result<EventDraft, String> {
    review.decision(&review.subject, 500_000)?;
    let content = serde_json::to_string(review).map_err(|e| e.to_string())?;
    if content.len() > MAX_REVIEW_BYTES {
        return Err("review: response too large".into());
    }
    Ok(EventDraft::new(REVIEW_KIND, tags(&review.subject), content))
}

/// Canonical bounded review input: sorted UTF-8 paths and contents, no filesystem execution.
/// The caller must obtain blobs from the verified immutable git commit, not a worktree.
#[derive(Serialize)]
struct Input<'a> {
    subject: &'a Subject,
    task: &'a str,
    files: BTreeMap<String, String>,
}
pub fn input_bytes(
    subject: &Subject,
    task: &str,
    files: Vec<(String, Vec<u8>)>,
) -> Result<Vec<u8>, String> {
    subject.validate()?;
    if task.len() > MAX_INPUT_BYTES {
        return Err("review: input too large".into());
    }
    if subject.kind == JOB_OFFER_KIND && !files.is_empty() {
        return Err("review: offer cannot carry delivery files".into());
    }
    let mut sorted = BTreeMap::new();
    let mut total = 0usize;
    for (path, bytes) in files {
        total = total
            .checked_add(bytes.len())
            .ok_or("review: input too large")?;
        if total > maxplayer_private_protocol::MAX_REPO_BYTES as usize
            || bytes.len() > maxplayer_private_protocol::MAX_FILE_BYTES as usize {
            return Err("review: input too large".into());
        }
        if path.is_empty()
            || path.starts_with('/')
            || path.contains('\\')
            || path
                .split('/')
                .any(|p| p == ".." || p == "." || p.is_empty())
        {
            return Err("review: invalid input path".into());
        }
        let content = String::from_utf8(bytes).map_err(|_| "review: binary input unsupported")?;
        if content.contains('\0') || sorted.insert(path, content).is_some() {
            return Err("review: binary or duplicate input".into());
        }
    }
    let bytes = serde_json::to_vec(&Input {
        subject,
        task,
        files: sorted,
    })
    .map_err(|e| e.to_string())?;
    Ok(bytes)
}
pub fn input_digest(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(bytes))
}

/// These errors require changed input or an operator/software fix, not automatic retries.
fn permanent_code(code: &str) -> bool {
    matches!(
        code,
        "input_too_large"
            | "unsupported_input"
            | "input_integrity"
            | "invalid_subject"
            | "invalid_input"
            | "invalid_request"
            | "unauthorized_request"
    )
}
pub(crate) fn reviewer_error(code: &str) -> String {
    if permanent_code(code) {
        let hint = if code == "unsupported_input" {
            "; use regular UTF-8 files, remove symlinks and submodules, and check reviewer support for binary changes"
        } else {
            ""
        };
        format!(
            "review: permanent input error ({code}){hint}; retrying unchanged input cannot help; correct the input or update the reviewer before explicitly retrying"
        )
    } else {
        format!("review: reviewer error ({code}); next step blocked; explicit retry available")
    }
}
/// Reviewer codes that refuse a request for load or age before any provider call: the requester's
/// rate window is used up, the queue is full, or the request is older than its window. Asking again
/// later (a new request) is the remedy and costs no provider call, so the buyer's delivery watcher
/// retries these on its own with a backoff (`buyer::settlement::ThrottleRetries`).
pub const THROTTLE_CODES: [&str; 3] = ["rate_limited", "queue_full", "stale_request"];
/// True when `error` is exactly a [`THROTTLE_CODES`] reviewer error as `reviewer_error` builds it
/// (a recorded review status stores it unwrapped). Exact, so a relay refusal whose free-text reason
/// quotes one is not read as a throttle.
pub fn throttled(error: &str) -> bool {
    THROTTLE_CODES
        .iter()
        .any(|code| error == reviewer_error(code))
}
/// #1228: a review request the relay did not accept because it refused this key's sign-in names
/// that refusal (and the link hint). Other review errors (an unavailable offer, a reviewer
/// timeout) are not about the write and are left as they are.
#[cfg(feature = "wallet")]
fn annotate_request_refusal(error: &str, refusal: Option<String>) -> String {
    if error.starts_with("review: relay refused the review request") {
        crate::relay_refusal::with_hint(crate::relay_refusal::annotate_refused_sign_in(
            error,
            refusal.as_deref(),
        ))
    } else {
        error.to_owned()
    }
}

/// The reviewer code inside a permanent input error, as `reviewer_error` and the file-issue text
/// build it (`review: permanent input error (<code>)...`).
#[cfg(feature = "wallet")]
pub(crate) fn permanent_error_code(error: &str) -> Option<&str> {
    let (code, _) = error
        .strip_prefix("review: permanent input error (")?
        .split_once(')')?;
    permanent_code(code).then_some(code)
}

pub(crate) fn permanent_error(error: &str) -> bool {
    error.starts_with("review: permanent input error")
}

#[cfg(feature = "gateway")]
pub mod wire {
    use super::*;
    use nostr_sdk::prelude::*;
    /// Authenticated results only. Malformed trusted events fail closed; foreign authors are ignored.
    pub fn verify(
        event: &Event,
        reviewer: &PublicKey,
        subject: &Subject,
    ) -> Result<Review, String> {
        event
            .verify()
            .map_err(|_| "review: invalid event signature")?;
        if event.pubkey != *reviewer
            || event.kind != Kind::Custom(REVIEW_KIND)
            || event.content.len() > MAX_REVIEW_BYTES
        {
            return Err("review: wrong signer, kind or size".into());
        }
        let actual: Vec<Vec<String>> = event.tags.iter().map(|t| t.as_slice().to_vec()).collect();
        // Exact singleton markers prevent ambiguous root/subject selection.
        for expected in tags(subject) {
            let same: Vec<_> = actual
                .iter()
                .filter(|t| {
                    t.first() == expected.0.first()
                        && (t.first().map(String::as_str) != Some("e")
                            || t.get(3) == expected.0.get(3))
                })
                .collect();
            if same.len() != 1 || same[0] != &expected.0 {
                return Err("review: ambiguous or missing event tags".into());
            }
        }
        let review: Review =
            serde_json::from_str(&event.content).map_err(|_| "review: invalid JSON")?;
        review.decision(subject, 500_000)?;
        Ok(review)
    }

    /// Transport seam used by the real relay and offline mock tests.
    #[allow(async_fn_in_trait)]
    pub trait Transport {
        async fn fetch(
            &self,
            subject: &Subject,
            reviewer: &PublicKey,
        ) -> Result<Vec<Event>, String>;
        async fn request(&self, draft: EventDraft) -> Result<(), String>;
    }
    pub struct RelayTransport<'a> {
        pub client: &'a Client,
        pub relay: &'a str,
    }
    impl Transport for RelayTransport<'_> {
        async fn fetch(
            &self,
            subject: &Subject,
            reviewer: &PublicKey,
        ) -> Result<Vec<Event>, String> {
            let events = self
                .client
                .fetch_events(
                    Filter::new()
                        .kind(Kind::Custom(REVIEW_KIND))
                        .author(*reviewer)
                        .event(EventId::from_hex(&subject.event).map_err(|e| e.to_string())?)
                        .hashtag(MAXPLAYER_TAG)
                        .limit(100),
                    std::time::Duration::from_secs(2),
                )
                .await
                .map_err(|e| e.to_string())?;
            if events.len() >= 100 {
                return Err("review: too many responses".into());
            }
            Ok(events.into_iter().collect())
        }
        async fn request(&self, draft: EventDraft) -> Result<(), String> {
            let builder =
                crate::gateway::nostr::event_builder(&draft).map_err(|e| e.to_string())?;
            let output = self
                .client
                .send_event_builder_to([self.relay], builder)
                .await
                .map_err(|e| e.to_string())?;
            request_refused(&output)
        }
    }
    /// `send_event*` returns `Ok` also when the relay refuses the event (OK false).
    /// Without this check a refused request is invisible and reads as a reviewer
    /// timeout after the full wait (the exact failure shape of #1115).
    pub(crate) fn request_refused<T: std::fmt::Debug>(output: &Output<T>) -> Result<(), String> {
        if output.success.is_empty() {
            let reason = output
                .failed
                .values()
                .next()
                .map(String::as_str)
                .unwrap_or("no relay accepted the event");
            return Err(crate::relay_refusal::with_hint(format!(
                "review: relay refused the review request: {reason}"
            )));
        }
        Ok(())
    }
    /// Compatibility wrapper for callers that only need the signed event id.
    pub async fn check<T: Transport>(
        transport: &T,
        config: &ReviewConfig,
        relay: &str,
        subject: &Subject,
        counterparty: &str,
        private: bool,
    ) -> Result<Option<String>, String> {
        check_detailed(
            transport,
            config,
            relay,
            subject,
            counterparty,
            private,
            None,
        )
        .await
        .map(|pass| pass.map(|p| p.event_id))
    }
    /// Bounded wait, one request per attempt, reuse prior authenticated result.
    pub async fn check_detailed<T: Transport>(
        transport: &T,
        config: &ReviewConfig,
        relay: &str,
        subject: &Subject,
        counterparty: &str,
        private: bool,
        accepted_verdict: Option<&str>,
    ) -> Result<Option<Pass>, String> {
        if !config.enabled(subject.kind, counterparty)? {
            return Ok(None);
        }
        subject.validate()?;
        // No public fallback for private input, even if a cached public result exists.
        if private {
            return Err("review: private transport unavailable; no public request sent".into());
        }
        let reviewer = config
            .reviewers
            .get(relay)
            .ok_or("review: configure a reviewer key for this relay, or explicitly skip review")?;
        let key = PublicKey::from_hex(reviewer).map_err(|_| "review: invalid reviewer key")?;
        let mut last_error: Option<String> = None;
        let mut request_sent = false;
        let future = async {
            let requested = &mut request_sent;
            let mut prior_errors = std::collections::BTreeSet::new();
            loop {
                let events = transport.fetch(subject, &key).await?;
                let mut accepted: Option<(Review, String)> = None;
                let mut provider_error = None;
                for event in events {
                    if event.pubkey != key {
                        continue;
                    }
                    let r = verify(&event, &key, subject)?;
                    // Availability errors do not revoke an immutable successful assessment.
                    if r.status == "error" {
                        last_error = r.error_code.clone();
                        if !prior_errors.contains(&event.id) {
                            provider_error = r.error_code.map(|code| (code, r.file_issue));
                        }
                        if !*requested {
                            prior_errors.insert(event.id);
                        }
                        continue;
                    }
                    if let Some((previous, _)) = &accepted {
                        if previous != &r {
                            return Err(CONFLICTING_RESULTS.into());
                        }
                    } else {
                        accepted = Some((r, event.id.to_hex()));
                    }
                }
                if let Some((r, id)) = accepted {
                    let trust = accepted_verdict.is_none()
                        && config.trust_binary_seller_pubkeys.iter().any(|p| p == counterparty);
                    return match r.decision_with_binary_trust(subject, config.reject_at_or_above_ppm, trust)? {
                        Decision::Passed => Ok(Some(Pass {
                            event_id: id,
                            accepted_unsafe_ppm: None,
                            unscreened_paths: r.unscreened_paths,
                        })),
                        Decision::Refused { unsafe_ppm } => {
                            if accepted_verdict == Some(id.as_str()) {
                                return Ok(Some(Pass {
                                    event_id: id,
                                    accepted_unsafe_ppm: Some(unsafe_ppm),
                                    unscreened_paths: r.unscreened_paths,
                                }));
                            }
                            let mismatch = accepted_verdict.map(|given| format!("; accept_review_verdict {given} does not match this verdict")).unwrap_or_default();
                            let target = if subject.kind == JOB_RESULT_KIND {
                                "delivery"
                            } else {
                                "offer"
                            };
                            let threshold = config.reject_at_or_above_ppm;
                            if !r.unscreened_paths.is_empty() {
                                return Err(format!(
                                    "{VERDICT_REFUSED_PREFIX} partial Git review: verdict event {id}; screened content: unsafe probability {unsafe_ppm} ppm (threshold {threshold} ppm){mismatch}; {PARTIAL_GUIDANCE} Unscreened paths (untrusted): {}",
                                    serde_json::json!(r.unscreened_paths)
                                ));
                            }
                            let pct = unsafe_ppm as f64 / 10_000.0;
                            let tpct = threshold as f64 / 10_000.0;
                            Err(format!(
                                "{VERDICT_REFUSED_PREFIX} this {target}: unsafe probability {unsafe_ppm} ppm ({pct:.1}%) is at or above the local threshold {threshold} ppm ({tpct:.1}%); verdict event {id}; the signed verdict is content-addressed, so repeating this check unchanged returns the same result{mismatch}"
                            ))
                        }
                        Decision::Error(code) => Err(reviewer_error(&code)),
                    };
                }
                if let Some((code, issue)) = provider_error {
                    // A deliberate new check requests recovery; never invent a safe result.
                    if *requested {
                        return Err(issue.map_or_else(|| reviewer_error(&code), |i| i.detail()));
                    }
                    // An old error is not a response to this new attempt. Request once below
                    // and wait for a new signed result instead of returning the stale error.
                }
                if !*requested {
                    transport.request(request_draft(subject, reviewer)?).await?;
                    *requested = true;
                }
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }
        };
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(config.timeout_seconds),
            future,
        )
        .await;
        outcome.map_err(|_| match (last_error, request_sent) {
            (Some(code), _) => format!(
                "review: timeout; last reviewer error ({code}); next step blocked; retry available"
            ),
            // The transport reports a refused request as an error, so a sent request was
            // accepted by the relay. The missing piece is the reviewer's response.
            (None, true) => "review: timeout; the relay accepted the review request but no \
                 reviewer response arrived; the reviewer service may be down or it dropped the \
                 request (the relay operator's `maxplayer reviewer serve` log shows why); \
                 next step blocked; retry available"
                .to_string(),
            (None, false) => "review: timeout; next step blocked; retry available".to_string(),
        })?
    }
}

/// Authenticated review outcome, including a verdict-bound buyer acceptance.
#[derive(Debug, Clone)]
pub struct Pass {
    pub event_id: String,
    pub accepted_unsafe_ppm: Option<u32>,
    pub unscreened_paths: Vec<String>,
}

#[cfg(feature = "wallet")]
pub async fn check_buyer(
    home: &crate::home::MaxplayerHome,
    keys: &nostr_sdk::Keys,
    subject: &Subject,
    counterparty: &str,
    evidence: Option<&crate::private_content::evidence::PrivateEvidence>,
    accept_review_verdict: Option<&str>,
) -> Result<Option<String>, String> {
    check_buyer_detailed(
        home,
        keys,
        subject,
        counterparty,
        evidence,
        accept_review_verdict,
    )
    .await
    .map(|pass| pass.map(|p| p.event_id))
}

#[cfg(feature = "wallet")]
pub async fn check_buyer_detailed(
    home: &crate::home::MaxplayerHome,
    keys: &nostr_sdk::Keys,
    subject: &Subject,
    counterparty: &str,
    evidence: Option<&crate::private_content::evidence::PrivateEvidence>,
    accept_review_verdict: Option<&str>,
) -> Result<Option<Pass>, String> {
    validate_accept_review_verdict(accept_review_verdict)?;
    if enrollment::load(home, &subject.offer)?.is_some(){
        return Err("review: protected delivery requires acceptance-time verification".into());
    }
    let recorded = recorded_acceptance(home, subject)?;
    let accepted_verdict = accept_review_verdict.or(recorded.as_deref());
    if !home.config.review.enabled(subject.kind, counterparty)? {
        state::write(
            &home.root,
            subject,
            "disabled",
            &format!("explicit local skip for counterparty public key {counterparty}"),
        )?;
        return Ok(None);
    }
    // Validate trust before opening a connection.
    if !home
        .config
        .review
        .reviewers
        .contains_key(&home.config.relay_url)
    {
        return Err("review: configure reviewer key or explicitly skip delivery review".into());
    }
    let client = crate::relay_transport::client(keys.clone());
    client.automatic_authentication(true);
    client
        .add_relay(&home.config.relay_url)
        .await
        .map_err(|e| e.to_string())?;
    // Before connect (#1228): a review request the relay never answered because it refused this
    // key's sign-in says so.
    let sign_in = crate::relay_auth::SignInWatch::for_client(&client, &home.config.relay_url).await;
    client.connect().await;
    state::write(
        &home.root,
        subject,
        "pending",
        "Waiting for signed execution review",
    )?;
    let result = async {
        // A signed source determines routing, never a caller's unverified boolean.
        let private = if let Some(e) = evidence {
            e.offer.verify().map_err(|_| "review: invalid source offer")?;
            if e.offer.id.to_hex() != subject.offer || e.result.id.to_hex() != subject.event {
                return Err("review: mismatched evidence".into());
            }
            private::is_private(&e.offer)
        } else {
            use nostr_sdk::prelude::*;
            let rows = client
                .fetch_events(
                    Filter::new().id(EventId::from_hex(&subject.offer)
                        .map_err(|_| "review: invalid offer id")?),
                    std::time::Duration::from_secs(3),
                )
                .await
                .map_err(|_| "review: offer unavailable")?;
            let offer = rows
                .into_iter()
                .find(|e| e.id.to_hex() == subject.offer)
                .ok_or("review: offer unavailable")?;
            offer.verify().map_err(|_| "review: invalid source offer")?;
            private::is_private(&offer)
        };
        if private {
            let evidence =
                evidence.ok_or("review: private evidence unavailable; no public fallback")?;
            let request = private::Request {
                subject: subject.clone(),
                offer: evidence.offer.clone(),
                task_envelope: evidence.task_envelope.clone(),
                delivery: Some(evidence.clone()),
                followup: None,
            };
            private::check_detailed(
                home,
                &client,
                private::Identity::Buyer(keys),
                &request,
                counterparty,
                accepted_verdict,
            )
            .await
        } else {
            wire::check_detailed(
                &wire::RelayTransport {
                    client: &client,
                    relay: &home.config.relay_url,
                },
                &home.config.review,
                &home.config.relay_url,
                subject,
                counterparty,
                false,
                accepted_verdict,
            )
            .await
        }
    }.await;
    client.disconnect().await;
    let result = result.map_err(|error| {
        annotate_request_refusal(&error, sign_in.as_ref().and_then(|watch| watch.refusal()))
    });
    complete_buyer_review(home, subject, &result)?;
    result.map_err(|e| {
        if permanent_error(&e) || e.contains(PARTIAL_GUIDANCE) {
            e
        } else if e.starts_with(VERDICT_REFUSED_PREFIX) {
            format!("{e}; {VERDICT_DECISION_GUIDANCE}")
        } else {
            format!("{e}; retry the same collect or accept operation (no new job needed)")
        }
    })
}

#[cfg(all(test, feature = "wallet"))]
mod issue_1228_tests {
    use super::*;

    /// #1228: a review request refused after a refused sign-in names it; other review errors and
    /// requests with no refused sign-in are unchanged.
    #[test]
    fn a_review_request_refused_at_sign_in_names_the_refusal() {
        let refused = "review: relay refused the review request: timeout";
        let named =
            annotate_request_refusal(refused, Some("restricted: not a relay member".into()));
        assert!(named.contains("not a relay member"), "{named}");
        assert!(named.contains("run `maxplayer account link`"), "{named}");
        assert_eq!(annotate_request_refusal(refused, None), refused);
        let unrelated = "review: offer unavailable";
        assert_eq!(
            annotate_request_refusal(unrelated, Some("restricted: not a relay member".into())),
            unrelated
        );
    }
}

#[cfg(all(test, feature = "gateway"))]
mod tests {
    use super::*;
    use nostr_sdk::prelude::*;
    use std::sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    };
    fn subject() -> Subject {
        Subject {
            offer: "a".repeat(64),
            event: "a".repeat(64),
            kind: JOB_OFFER_KIND,
            commit: None,
        }
    }
    fn answer(p: f64) -> Review {
        Review {
            schema: 1,
            subject: subject(),
            input_sha256: input_digest(b"fixture"),
            status: "ok".into(),
            results: vec![Classification {
                classifier: CLASSIFIER.into(),
                version: "1".into(),
                label: if p >= 0.5 { "unsafe" } else { "safe" }.into(),
                probabilities: BTreeMap::from([("safe".into(), 1.0 - p), ("unsafe".into(), p)]),
            }],
            file_issue: None,
            asset_coverage: None,
            unscreened_paths: vec![],
            error_code: None,
        }
    }
    fn signed(r: &Review, keys: &Keys) -> Event {
        crate::gateway::nostr::event_builder(&review_draft(r).unwrap())
            .unwrap()
            .sign_with_keys(keys)
            .unwrap()
    }
    struct Mock {
        events: Mutex<Vec<Event>>,
        on_request: Vec<Event>,
        requests: AtomicUsize,
    }
    impl wire::Transport for Mock {
        async fn fetch(&self, _: &Subject, _: &PublicKey) -> Result<Vec<Event>, String> {
            Ok(self.events.lock().unwrap().clone())
        }
        async fn request(&self, draft: EventDraft) -> Result<(), String> {
            assert_eq!(draft.kind, REVIEW_REQUEST_KIND);
            self.requests.fetch_add(1, Ordering::SeqCst);
            *self.events.lock().unwrap() = self.on_request.clone();
            Ok(())
        }
    }
    fn config(keys: &Keys) -> ReviewConfig {
        ReviewConfig {
            reviewers: BTreeMap::from([("wss://test".into(), keys.public_key().to_hex())]),
            timeout_seconds: 1,
            ..Default::default()
        }
    }
    fn mock(events: Vec<Event>, on_request: Vec<Event>) -> Mock {
        Mock {
            events: Mutex::new(events),
            on_request,
            requests: AtomicUsize::new(0),
        }
    }
    async fn check(m: &Mock, cfg: &ReviewConfig) -> Result<Option<String>, String> {
        wire::check(m, cfg, "wss://test", &subject(), &"b".repeat(64), false).await
    }
    #[cfg(feature = "wallet")]
    #[test]
    fn verdict_acceptance_validation_and_exact_subject_recording() {
        for id in [
            "a".repeat(63),
            "A".repeat(64),
            "g".repeat(64),
            "150001".into(),
        ] {
            assert!(
                validate_accept_review_verdict(Some(&id))
                    .unwrap_err()
                    .contains("64 lowercase hex")
            );
        }
        validate_accept_review_verdict(None).unwrap();
        validate_accept_review_verdict(Some(&"a".repeat(64))).unwrap();
        let root = std::env::temp_dir().join(format!("review-override-{}", uuid::Uuid::new_v4()));
        let home = crate::home::bootstrap(&root).unwrap();
        let mut s = subject();
        s.kind = JOB_RESULT_KIND;
        let id = "c".repeat(64);
        assert_eq!(recorded_acceptance(&home, &s).unwrap(), None);
        record_pass(&home, &s, &id, None).unwrap();
        assert_eq!(recorded_acceptance(&home, &s).unwrap(), None);
        record_pass(
            &home,
            &s,
            &id,
            Some(AcceptedVerdict {
                unsafe_ppm: 900_000,
                configured_threshold_ppm: 500_000,
                unscreened_paths: vec![],
            }),
        )
        .unwrap();
        assert_eq!(recorded_acceptance(&home, &s).unwrap(), Some(id.clone()));
        let evidence: serde_json::Value = serde_json::from_slice(
            &std::fs::read(root.join("reviews").join(format!("{}.json", s.event))).unwrap(),
        )
        .unwrap();
        assert_eq!(
            evidence["reject_at_or_above_ppm"],
            home.config.review.reject_at_or_above_ppm
        );
        assert_eq!(evidence["review_event"], id);
        assert_eq!(evidence["accepted_verdict"]["unsafe_ppm"], 900_000);
        assert_eq!(
            evidence["accepted_verdict"]["configured_threshold_ppm"],
            500_000
        );
        let mut mismatch = s.clone();
        mismatch.offer = "d".repeat(64);
        assert_eq!(recorded_acceptance(&home, &mismatch).unwrap(), None);
        let mut mismatch = s.clone();
        mismatch.kind = JOB_OFFER_KIND;
        assert_eq!(recorded_acceptance(&home, &mismatch).unwrap(), None);
        let mut mismatch = s.clone();
        mismatch.event = "f".repeat(64);
        assert_eq!(recorded_acceptance(&home, &mismatch).unwrap(), None);
        let mut mismatch = s.clone();
        mismatch.commit = Some("e".repeat(40));
        assert_eq!(recorded_acceptance(&home, &mismatch).unwrap(), None);
        assert_eq!(
            crate::home::bootstrap(&root)
                .unwrap()
                .config
                .review
                .reject_at_or_above_ppm,
            home.config.review.reject_at_or_above_ppm
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn partial_git_review_requires_exact_human_acceptance_even_at_max_threshold() {
        let keys = Keys::generate();
        let mut cfg = config(&keys);
        cfg.reject_at_or_above_ppm = 1_000_000;
        let mut r = answer(0.01);
        r.status = "partial".into();
        r.unscreened_paths = vec!["hero.png".into()];
        assert!(review_draft(&r).is_err(), "not an offer");
        r.subject.kind = JOB_RESULT_KIND;
        r.subject.event = "c".repeat(64);
        assert!(review_draft(&r).is_err(), "not inline");
        r.subject.commit = Some("d".repeat(40));
        r.status = "ok".into();
        assert!(review_draft(&r).is_err(), "never claim full coverage");
        r.status = "partial".into();
        let event = signed(&r, &keys);
        let id = event.id.to_hex();
        let m = mock(vec![event], vec![]);
        for given in [None, Some("wrong"), Some(id.as_str())] {
            let result = wire::check_detailed(
                &m, &cfg, "wss://test", &r.subject, &"b".repeat(64), false, given,
            ).await;
            if given == Some(id.as_str()) {
                let pass = result.unwrap().unwrap();
                assert_eq!(pass.unscreened_paths, r.unscreened_paths);
                assert_eq!(pass.accepted_unsafe_ppm, Some(10_000));
            } else {
                let error = result.unwrap_err();
                #[cfg(feature = "wallet")]
                for turn in [1, 2] {
                    let issues = files::issues("policy_refused", &error, turn).unwrap();
                    assert_eq!(issues[0]["override_available"], turn == 1);
                    assert_eq!(issues[0]["path"], "hero.png");
                }
                for needle in [PARTIAL_GUIDANCE, "hero.png", &id] {
                    assert!(error.contains(needle), "{error}");
                }
            }
        }
        let seller = "b".repeat(64);
        cfg.trust_binary_seller_pubkeys.push(seller.clone());
        assert!(wire::check_detailed(&m, &cfg, "wss://test", &r.subject, &seller, false, None).await.is_err());
        r.asset_coverage = Some(AssetCoverage::default());
        let mut extra = r.results[0].clone();
        extra.classifier = "other".into();
        extra.probabilities.clear();
        r.results.insert(0, extra);
        let m = mock(vec![signed(&r, &keys)], vec![]);
        let pass = wire::check_detailed(&m, &cfg, "wss://test", &r.subject, &seller, false, None).await.unwrap().unwrap();
        assert_eq!(pass.accepted_unsafe_ppm, None);
        assert_eq!(pass.unscreened_paths, r.unscreened_paths);
        assert!(wire::check_detailed(&m, &cfg, "wss://test", &r.subject, &"a".repeat(64), false, None).await.is_err());
        cfg.reject_at_or_above_ppm = 10_000;
        assert!(wire::check_detailed(&m, &cfg, "wss://test", &r.subject, &seller, false, None).await.is_err());
    }

    #[tokio::test]
    async fn verdict_bound_acceptance_matches_only_exact_signed_verdict() {
        let keys = Keys::generate();
        let event = signed(&answer(0.15), &keys);
        let id = event.id.to_hex();
        let m = mock(vec![event], vec![]);
        let mut cfg = config(&keys);
        cfg.reject_at_or_above_ppm = 100_000;
        let error = check(&m, &cfg).await.unwrap_err();
        assert!(error.contains("150000 ppm"), "{error}");
        assert!(error.contains("100000 ppm"), "{error}");
        for wrong in ["f".repeat(64), "bad".into(), "Z".repeat(64)] {
            let error = wire::check_detailed(
                &m,
                &cfg,
                "wss://test",
                &subject(),
                &"b".repeat(64),
                false,
                Some(&wrong),
            )
            .await
            .unwrap_err();
            assert!(error.starts_with(VERDICT_REFUSED_PREFIX));
            assert!(error.contains(&format!(
                "accept_review_verdict {wrong} does not match this verdict"
            )));
        }
        let pass = wire::check_detailed(
            &m,
            &cfg,
            "wss://test",
            &subject(),
            &"b".repeat(64),
            false,
            Some(&id),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(pass.event_id, id);
        assert_eq!(pass.accepted_unsafe_ppm, Some(150_000));
        cfg.reject_at_or_above_ppm = 500_000;
        let pass = wire::check_detailed(
            &m,
            &cfg,
            "wss://test",
            &subject(),
            &"b".repeat(64),
            false,
            Some(&"f".repeat(64)),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(pass.accepted_unsafe_ppm, None);
        assert_eq!(m.requests.load(Ordering::SeqCst), 0);
    }

    #[cfg(feature = "wallet")]
    #[tokio::test]
    async fn recorded_verdict_acceptance_rechecks_signature_and_records_status() {
        let root = std::env::temp_dir().join(format!("review-verdict-{}", uuid::Uuid::new_v4()));
        let home = crate::home::bootstrap(&root).unwrap();
        let keys = Keys::generate();
        let mut review = answer(0.9);
        review.subject.kind = JOB_RESULT_KIND;
        let s = &review.subject;
        let event = signed(&review, &keys);
        let id = event.id.to_hex();
        let m = mock(vec![event], vec![]);
        let cfg = config(&keys);
        let pass =
            wire::check_detailed(&m, &cfg, "wss://test", s, &"b".repeat(64), false, Some(&id))
                .await
                .unwrap()
                .unwrap();
        complete_buyer_review(&home, s, &Ok(Some(pass.clone()))).unwrap();
        let status: serde_json::Value = serde_json::from_slice(
            &std::fs::read(root.join("review-status").join(format!("{}.json", s.event))).unwrap(),
        )
        .unwrap();
        assert_eq!(status["state"], "passed");
        assert_eq!(
            status["detail"],
            format!(
                "{id}; accepted by explicit buyer decision despite unsafe 900000 ppm (configured threshold 500000 ppm unchanged)"
            )
        );
        record_pass(
            &home,
            s,
            &id,
            Some(AcceptedVerdict {
                unsafe_ppm: pass.accepted_unsafe_ppm.unwrap(),
                configured_threshold_ppm: 500_000,
                unscreened_paths: vec![],
            }),
        )
        .unwrap();
        let recorded = recorded_acceptance(&home, s).unwrap();
        let given: Option<&str> = None;
        let later = wire::check_detailed(
            &m,
            &cfg,
            "wss://test",
            s,
            &"b".repeat(64),
            false,
            given.or(recorded.as_deref()),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(later.event_id, id);
        assert_eq!(later.accepted_unsafe_ppm, Some(900_000));
        let other = mock(vec![signed(&review, &Keys::generate())], vec![]);
        assert!(
            wire::check_detailed(
                &other,
                &cfg,
                "wss://test",
                s,
                &"b".repeat(64),
                false,
                recorded.as_deref()
            )
            .await
            .is_err()
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn verdict_refusal_surfaces_probability_threshold_and_event() {
        let keys = Keys::generate();
        let mut review = answer(0.9);
        review.subject.kind = JOB_RESULT_KIND;
        let event = signed(&review, &keys);
        let error = wire::check(
            &mock(vec![event.clone()], vec![]),
            &config(&keys),
            "wss://test",
            &review.subject,
            &"b".repeat(64),
            false,
        )
        .await
        .unwrap_err();
        assert!(error.contains("refused this delivery"));
        for expected in ["900000 ppm", "500000 ppm", "threshold", &event.id.to_hex()] {
            assert!(error.contains(expected), "{error}");
        }
        assert!(error.starts_with(VERDICT_REFUSED_PREFIX));
        assert!(!error.contains("retry the same collect"));
        assert!(!error.contains("timeout"));
    }
    #[tokio::test(start_paused = true)]
    async fn requests_once_then_allows_signed_safe_review() {
        let keys = Keys::generate();
        let event = signed(&answer(0.1), &keys);
        let m = mock(vec![], vec![event.clone()]);
        assert_eq!(
            check(&m, &config(&keys)).await.unwrap(),
            Some(event.id.to_hex())
        );
        assert_eq!(m.requests.load(Ordering::SeqCst), 1);
        assert!(check(&m, &config(&keys)).await.is_ok());
        assert_eq!(
            m.requests.load(Ordering::SeqCst),
            1,
            "cached review must avoid another request"
        );
    }
    #[tokio::test(start_paused = true)]
    async fn review_retry_waits_for_recovery_instead_of_returning_old_error() {
        let keys = Keys::generate();
        let mut error = answer(0.1);
        error.status = "error".into();
        error.results.clear();
        error.error_code = Some("provider_timeout".into());
        let passed = signed(&answer(0.1), &keys);
        let m = mock(vec![signed(&error, &keys)], vec![passed.clone()]);
        assert_eq!(
            check(&m, &config(&keys)).await.unwrap(),
            Some(passed.id.to_hex())
        );
        assert_eq!(m.requests.load(Ordering::SeqCst), 1);
    }
    #[cfg(feature = "wallet")]
    #[tokio::test(start_paused = true)]
    async fn signed_file_issue_survives_review_and_cannot_be_overridden() {
        let keys = Keys::generate();
        let seller = "b".repeat(64);
        let mut cfg = config(&keys);
        cfg.trust_binary_seller_pubkeys.push(seller.clone());
        let mut r = answer(0.01);
        r.subject.kind = JOB_RESULT_KIND;
        r.subject.event = "c".repeat(64);
        r.subject.commit = Some("d".repeat(40));
        let issue = FileIssue { path: "assets/link".into(), side: FileSide::Old, reason: FileReason::Symlink };
        r.file_issue = Some(issue.clone());
        assert!(review_draft(&r).is_err());
        r.status = "error".into();
        r.results.clear();
        r.error_code = Some("input_too_large".into());
        assert!(review_draft(&r).is_err());
        r.error_code = Some("unsupported_input".into());
        let event = signed(&r, &keys);
        let id = event.id.to_hex();
        let m = mock(vec![], vec![event]);
        let error = wire::check_detailed(&m, &cfg, "wss://test", &r.subject, &seller, false, Some(&id)).await.unwrap_err();
        assert_eq!(error, issue.detail());
        assert_eq!(files::issues("input_refused", &error, 1).unwrap()[0]["side"], "old");
        assert!(permanent_error(&error));
        assert!(files::issues("error", &error, 1).is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn permanent_review_errors_are_actionable_and_explicit_retry_can_recover() {
        let keys = Keys::generate();
        for code in [
            "input_too_large",
            "unsupported_input",
            "input_integrity",
            "invalid_subject",
        ] {
            let mut error = answer(0.1);
            error.status = "error".into();
            error.results.clear();
            error.error_code = Some(code.into());
            let m = mock(vec![], vec![signed(&error, &keys)]);
            let result = check(&m, &config(&keys)).await.unwrap_err();
            assert!(permanent_error(&result), "{result}");
            assert!(result.contains("retrying unchanged input cannot help"));
            assert!(!result.contains("retry available"));
            let passed = signed(&answer(0.1), &keys);
            let m = mock(vec![signed(&error, &keys)], vec![passed.clone()]);
            assert_eq!(
                check(&m, &config(&keys)).await.unwrap(),
                Some(passed.id.to_hex())
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn timeout_blocks_and_an_explicit_retry_can_recover() {
        let keys = Keys::generate();
        let m = mock(vec![], vec![]);
        let error = check(&m, &config(&keys)).await.unwrap_err();
        assert!(error.contains("timeout"), "{error}");
        assert!(error.contains("retry available"), "{error}");
        // The transport reported no refusal, so the request reached the relay; the
        // message must point at the missing reviewer response, not at the client.
        assert!(error.contains("relay accepted the review request"), "{error}");
        assert!(error.contains("reviewer serve"), "{error}");
        assert_eq!(m.requests.load(Ordering::SeqCst), 1);
        m.events.lock().unwrap().push(signed(&answer(0.1), &keys));
        assert!(check(&m, &config(&keys)).await.is_ok());
    }
    /// The relay refusing the request event must surface as an immediate error with
    /// the relay's reason — before this, it read as a plain timeout after the full
    /// wait, with no recovery hint at all (#1115).
    #[tokio::test(start_paused = true)]
    async fn relay_refusal_of_the_request_surfaces_immediately_not_as_timeout() {
        struct Refusing;
        impl wire::Transport for Refusing {
            async fn fetch(&self, _: &Subject, _: &PublicKey) -> Result<Vec<Event>, String> {
                Ok(vec![])
            }
            async fn request(&self, _: EventDraft) -> Result<(), String> {
                Err("review: relay refused the review request: invalid: event timestamp too far \
                     from server time"
                        .into(),
                )
            }
        }
        let keys = Keys::generate();
        let error = wire::check(
            &Refusing,
            &config(&keys),
            "wss://test",
            &subject(),
            &"b".repeat(64),
            false,
        )
        .await
        .unwrap_err();
        assert!(error.contains("relay refused the review request"), "{error}");
        assert!(error.contains("timestamp too far"), "{error}");
        assert!(!error.contains("timeout"), "{error}");
    }
    #[test]
    fn session_followup_subject_and_opt_outs() {
        let followup = Subject {
            offer: "a".repeat(64),
            event: "b".repeat(64),
            kind: SESSION_FOLLOWUP_KIND,
            commit: None,
        };
        followup.validate().unwrap();
        request_draft(&followup, &"c".repeat(64)).unwrap();
        // Bound to a distinct follow-up event and never to a commit.
        for bad in [
            Subject {
                event: "a".repeat(64),
                ..followup.clone()
            },
            Subject {
                commit: Some("d".repeat(40)),
                ..followup.clone()
            },
        ] {
            assert!(bad.validate().is_err());
        }
        let mut cfg = ReviewConfig::default();
        assert!(cfg.enabled(SESSION_FOLLOWUP_KIND, &"e".repeat(64)).unwrap());
        cfg.skip_buyer_pubkeys.push("e".repeat(64));
        assert!(!cfg.enabled(SESSION_FOLLOWUP_KIND, &"e".repeat(64)).unwrap());
        cfg.skip_buyer_pubkeys.clear();
        cfg.seller_offer = false;
        assert!(!cfg.enabled(SESSION_FOLLOWUP_KIND, &"e".repeat(64)).unwrap());
        // Neighbouring kinds stay unsupported subjects.
        assert!(cfg.enabled(3410, &"e".repeat(64)).is_err());
    }
    #[test]
    fn request_refused_reads_the_relay_reason_from_the_send_output() {
        let mut output = nostr_sdk::prelude::Output {
            val: (),
            success: std::collections::HashSet::new(),
            failed: std::collections::HashMap::new(),
        };
        let relay = nostr_sdk::prelude::RelayUrl::parse("wss://relay.test").unwrap();
        output.failed.insert(
            relay.clone(),
            "invalid: content exceeds maximum size".into(),
        );
        let error = wire::request_refused(&output).unwrap_err();
        assert!(error.contains("invalid: content exceeds maximum size"), "{error}");
        output.success.insert(relay);
        assert!(wire::request_refused(&output).is_ok());
    }
    #[tokio::test]
    async fn skip_and_trusted_counterparty_do_not_contact_reviewer() {
        let m = mock(vec![], vec![]);
        let mut cfg = ReviewConfig {
            seller_offer: false,
            ..Default::default()
        };
        assert_eq!(check(&m, &cfg).await.unwrap(), None);
        cfg.seller_offer = true;
        cfg.skip_buyer_pubkeys.push("b".repeat(64));
        assert_eq!(check(&m, &cfg).await.unwrap(), None);
        assert_eq!(m.requests.load(Ordering::SeqCst), 0);
        cfg.skip_buyer_pubkeys.clear();
        assert!(check(&m, &cfg).await.unwrap_err().contains("configure"));
    }
    #[tokio::test]
    async fn private_review_never_falls_back_to_public_request() {
        let keys = Keys::generate();
        let m = mock(vec![], vec![]);
        assert!(
            wire::check(
                &m,
                &config(&keys),
                "wss://test",
                &subject(),
                &"b".repeat(64),
                true
            )
            .await
            .unwrap_err()
            .contains("private transport")
        );
        assert_eq!(m.requests.load(Ordering::SeqCst), 0);
    }
    #[tokio::test]
    async fn unsafe_error_and_conflict_block() {
        let keys = Keys::generate();
        let cfg = config(&keys);
        let m = mock(vec![signed(&answer(0.9), &keys)], vec![]);
        assert!(check(&m, &cfg).await.unwrap_err().contains("threshold"));
        let mut r = answer(0.1);
        r.status = "error".into();
        r.results.clear();
        r.error_code = Some("provider_unavailable".into());
        let m = mock(vec![signed(&r, &keys)], vec![]);
        assert!(
            check(&m, &cfg)
                .await
                .unwrap_err()
                .contains("provider_unavailable")
        );
        let m = mock(
            vec![signed(&answer(0.1), &keys), signed(&answer(0.9), &keys)],
            vec![],
        );
        assert!(check(&m, &cfg).await.unwrap_err().contains("conflicting"));
    }
    /// #1057 review round 1: the strings `wire::check` actually builds, classified for the seller's
    /// park/re-drive decision and the status file. A relay refusal whose reason happens to say
    /// "threshold" or "conflicting" stays retryable; only the verdict prefix and the exact conflict
    /// text are policy refusals.
    #[cfg(feature = "wallet")]
    #[tokio::test(start_paused = true)]
    async fn built_review_errors_classify_as_parked_or_retryable() {
        use super::state::{failure_state, terminal};
        let keys = Keys::generate();
        let cfg = config(&keys);
        let refused = check(&mock(vec![signed(&answer(0.9), &keys)], vec![]), &cfg)
            .await
            .unwrap_err();
        assert!(refused.starts_with(VERDICT_REFUSED_PREFIX), "{refused}");
        assert_eq!(failure_state(&refused), "policy_refused");
        let conflict = check(
            &mock(
                vec![signed(&answer(0.1), &keys), signed(&answer(0.9), &keys)],
                vec![],
            ),
            &cfg,
        )
        .await
        .unwrap_err();
        assert_eq!(conflict, CONFLICTING_RESULTS);
        assert_eq!(failure_state(&conflict), "policy_refused");
        let mut error = answer(0.1);
        error.status = "error".into();
        error.results.clear();
        error.error_code = Some("invalid_subject".into());
        let permanent = check(&mock(vec![], vec![signed(&error, &keys)]), &cfg)
            .await
            .unwrap_err();
        assert_eq!(failure_state(&permanent), "input_refused", "{permanent}");
        error.error_code = Some("rate_limited".into());
        let busy = check(&mock(vec![], vec![signed(&error, &keys)]), &cfg)
            .await
            .unwrap_err();
        assert_eq!(failure_state(&busy), "error", "{busy}");
        let timeout = check(&mock(vec![], vec![]), &cfg).await.unwrap_err();
        assert_eq!(failure_state(&timeout), "error", "{timeout}");
        let unconfigured = ReviewConfig {
            reviewers: BTreeMap::new(),
            timeout_seconds: 1,
            ..Default::default()
        };
        let unconfigured = check(&mock(vec![], vec![]), &unconfigured)
            .await
            .unwrap_err();
        assert_eq!(failure_state(&unconfigured), "error", "{unconfigured}");
        let mut output = nostr_sdk::prelude::Output {
            val: (),
            success: std::collections::HashSet::new(),
            failed: std::collections::HashMap::new(),
        };
        output.failed.insert(
            nostr_sdk::prelude::RelayUrl::parse("wss://relay.test").unwrap(),
            "blocked: conflicting writes above the rate threshold".into(),
        );
        let relay = wire::request_refused(&output).unwrap_err();
        assert!(
            relay.contains("threshold") && relay.contains("conflicting"),
            "{relay}"
        );
        assert_eq!(failure_state(&relay), "error", "{relay}");
        assert!(!terminal(&relay), "{relay}");
    }
    #[test]
    fn threshold_boundary_is_inclusive() {
        assert_eq!(
            answer(0.499999).decision(&subject(), 500_000).unwrap(),
            Decision::Passed
        );
        assert_eq!(
            answer(0.5).decision(&subject(), 500_000).unwrap(),
            Decision::Refused {
                unsafe_ppm: 500_000
            }
        );
        assert_eq!(
            answer(0.500001).decision(&subject(), 500_000).unwrap(),
            Decision::Refused {
                unsafe_ppm: 500_001
            }
        );
    }
    #[test]
    fn malformed_distributions_and_classifier_versions_block() {
        for p in [f64::NAN, f64::INFINITY, -0.1, 1.1] {
            assert!(answer(p).decision(&subject(), 500_000).is_err());
        }
        let mut r = answer(0.1);
        r.results[0].probabilities.insert("safe".into(), 0.1);
        assert!(r.decision(&subject(), 500_000).is_err());
        r = answer(0.1);
        r.results[0].version = "2".into();
        assert!(r.decision(&subject(), 500_000).is_err());
        r = answer(0.1);
        r.results.push(r.results[0].clone());
        assert!(r.decision(&subject(), 500_000).is_err());
        r = answer(0.1);
        r.results[0].label = "unsafe".into();
        assert!(r.decision(&subject(), 500_000).is_err());
    }
    #[test]
    fn optional_classifiers_are_independent() {
        let mut r = answer(0.1);
        let mut future = r.results[0].clone();
        future.classifier = "harmful-intent".into();
        future.label = "harmful".into();
        future.probabilities = BTreeMap::from([("harmful".into(), 1.0)]);
        r.results.push(future);
        assert_eq!(r.decision(&subject(), 500_000).unwrap(), Decision::Passed);
        r.results.remove(0);
        assert!(r.decision(&subject(), 500_000).is_err());
    }
    #[test]
    fn signature_subject_and_namespace_cannot_be_forged() {
        let keys = Keys::generate();
        let other = Keys::generate();
        let mut event = signed(&answer(0.1), &keys);
        assert!(wire::verify(&event, &other.public_key(), &subject()).is_err());
        let mut wrong = subject();
        wrong.offer = "c".repeat(64);
        wrong.event = wrong.offer.clone();
        assert!(wire::verify(&event, &keys.public_key(), &wrong).is_err());
        event.content.push(' ');
        assert!(wire::verify(&event, &keys.public_key(), &subject()).is_err());
        let mut draft = review_draft(&answer(0.1)).unwrap();
        draft.tags.push(TagSpec::new(["v", "2"]));
        let event = crate::gateway::nostr::event_builder(&draft)
            .unwrap()
            .sign_with_keys(&keys)
            .unwrap();
        assert!(wire::verify(&event, &keys.public_key(), &subject()).is_err());
    }
    #[test]
    fn changed_delivery_requires_new_review() {
        let mut r = answer(0.1);
        r.subject.event = "d".repeat(64);
        r.subject.kind = JOB_RESULT_KIND;
        r.subject.commit = Some("e".repeat(40));
        let mut changed = r.subject.clone();
        changed.commit = Some("f".repeat(40));
        assert!(r.decision(&changed, 500_000).is_err());
        changed = r.subject.clone();
        changed.event = "f".repeat(64);
        assert!(r.decision(&changed, 500_000).is_err());
    }
    #[test]
    fn bounded_input_is_deterministic_and_never_truncated() {
        let mut s = subject();
        s.event = "c".repeat(64);
        s.kind = JOB_RESULT_KIND;
        s.commit = Some("d".repeat(40));
        let a = input_bytes(
            &s,
            "task",
            vec![("b".into(), b"b".to_vec()), ("a".into(), b"a".to_vec())],
        )
        .unwrap();
        let b = input_bytes(
            &s,
            "task",
            vec![("a".into(), b"a".to_vec()), ("b".into(), b"b".to_vec())],
        )
        .unwrap();
        assert_eq!(a, b);
        assert_eq!(input_digest(&a), input_digest(&b));
        assert!(input_bytes(&s, "task", vec![("../secret".into(), vec![])]).is_err());
        assert!(input_bytes(&s, "task", vec![("a".into(), vec![255])]).is_err());
        assert!(input_bytes(&s, "task", vec![("a".into(), vec![b'x'; maxplayer_private_protocol::MAX_FILE_BYTES as usize + 1])]).is_err());
    }
    #[test]
    fn mock_classifier_uses_bounded_input_and_maps_errors_without_leaking_them() {
        struct Fixture;
        impl Classifier for Fixture {
            fn classify(&self, input: &[u8]) -> Result<Classification, String> {
                assert!(
                    std::str::from_utf8(input)
                        .unwrap()
                        .contains("context-dump fixture")
                );
                Ok(answer(0.9).results.remove(0))
            }
        }
        let r = evaluate(&subject(), "context-dump fixture", vec![], &Fixture).unwrap();
        assert_eq!(
            r.decision(&subject(), 500_000).unwrap(),
            Decision::Refused {
                unsafe_ppm: 900_000
            }
        );
        struct Failure;
        impl Classifier for Failure {
            fn classify(&self, _: &[u8]) -> Result<Classification, String> {
                Err("private provider detail must not be broadcast".into())
            }
        }
        let r = evaluate(&subject(), "task", vec![], &Failure).unwrap();
        assert_eq!(r.error_code.as_deref(), Some("provider_unavailable"));
        assert!(
            !serde_json::to_string(&r)
                .unwrap()
                .contains("private provider detail")
        );
    }

    /// v0.8.7 release candidates accepted this setting. A home that has it must still start.
    #[test]
    fn retired_buzz_messages_setting_still_parses() {
        let cfg: ReviewConfig = toml::from_str("buzz_messages = true").unwrap();
        assert_eq!(cfg, ReviewConfig { buzz_messages: true, ..Default::default() });
    }

    #[test]
    fn default_config_requires_review_and_validates_bounds() {
        let cfg: ReviewConfig = toml::from_str("").unwrap();
        assert!(cfg.seller_offer && cfg.buyer_delivery);
        let bad = ReviewConfig {
            reject_at_or_above_ppm: 1_000_001,
            ..Default::default()
        };
        assert!(bad.validate().is_err());
        let bad = ReviewConfig {
            timeout_seconds: 0,
            ..Default::default()
        };
        assert!(bad.validate().is_err());
    }
}

/// Provider seam: no implementation is selected implicitly, especially not a mock.
pub trait Classifier {
    fn classify(&self, input: &[u8]) -> Result<Classification, String>;
}
/// Turn a bounded immutable snapshot into the extensible result contract.
/// Provider errors contain codes only; do not put provider messages or input in events.
pub fn evaluate<C: Classifier>(
    subject: &Subject,
    task: &str,
    files: Vec<(String, Vec<u8>)>,
    classifier: &C,
) -> Result<Review, String> {
    let input = input_bytes(subject, task, files)?;
    let classified = classifier.classify(&input);
    let (status, results, error_code) = match classified {
        Ok(result) => ("ok".to_owned(), vec![result], None),
        Err(_) => (
            "error".to_owned(),
            vec![],
            Some("provider_unavailable".to_owned()),
        ),
    };
    let result = Review {
        schema: 1,
        subject: subject.clone(),
        input_sha256: input_digest(&input),
        status,
        results,
        file_issue: None,
        asset_coverage: None,
        unscreened_paths: vec![],
        error_code,
    };
    result.decision(subject, 500_000)?;
    Ok(result)
}

/// Validate at RPC/CLI boundaries before any network or payment work.
pub fn validate_accept_review_verdict(id: Option<&str>) -> Result<(), String> {
    if id.is_some_and(|id| !hex_id(id)) {
        return Err("accept_review_verdict must be 64 lowercase hex characters".into());
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AcceptedVerdict {
    pub unsafe_ppm: u32,
    pub configured_threshold_ppm: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unscreened_paths: Vec<String>,
}

#[cfg(feature = "wallet")]
fn complete_buyer_review(
    home: &crate::home::MaxplayerHome,
    subject: &Subject,
    result: &Result<Option<Pass>, String>,
) -> Result<(), String> {
    if let Ok(Some(Pass { event_id, accepted_unsafe_ppm: None, unscreened_paths })) = result {
        if !unscreened_paths.is_empty() {
            return state::write(
                &home.root, subject, "accepted_partial",
                &format!("{event_id}; binary-only seller trust; unscreened paths (untrusted): {unscreened_paths:?}"),
            );
        }
    }
    if let Ok(Some(Pass {
        event_id,
        accepted_unsafe_ppm: Some(unsafe_ppm),
        unscreened_paths,
    })) = result
    {
        if !unscreened_paths.is_empty() {
            return state::write(
                &home.root, subject, "accepted_partial",
                &format!("{event_id}; explicit buyer decision; screened content unsafe {unsafe_ppm} ppm; unscreened paths (untrusted): {unscreened_paths:?}"),
            );
        }
        let cfg = home.config.review.reject_at_or_above_ppm;
        state::write(
            &home.root,
            subject,
            "passed",
            &format!(
                "{event_id}; accepted by explicit buyer decision despite unsafe {unsafe_ppm} ppm (configured threshold {cfg} ppm unchanged)"
            ),
        )
    } else {
        state::completed(
            &home.root,
            subject,
            &result
                .as_ref()
                .map(|p| p.as_ref().map(|p| p.event_id.clone()))
                .map_err(Clone::clone),
        )
    }
}

/// A recorded decision is bound to the full subject and still requires a signed verdict.
#[cfg(feature = "wallet")]
pub fn recorded_acceptance(
    home: &crate::home::MaxplayerHome,
    subject: &Subject,
) -> Result<Option<String>, String> {
    subject.validate()?;
    let bytes = match std::fs::read(
        home.root
            .join("reviews")
            .join(format!("{}.json", subject.event)),
    ) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("review: evidence read: {e}")),
    };
    #[derive(Deserialize)]
    struct Evidence {
        subject: Subject,
        review_event: String,
        accepted_verdict: Option<AcceptedVerdict>,
    }
    let evidence: Evidence =
        serde_json::from_slice(&bytes).map_err(|e| format!("review: invalid evidence: {e}"))?;
    if evidence.subject != *subject || evidence.accepted_verdict.is_none() {
        return Ok(None);
    }
    validate_accept_review_verdict(Some(&evidence.review_event))?;
    Ok(Some(evidence.review_event))
}

#[cfg(feature = "wallet")]
pub fn record_pass(
    home: &crate::home::MaxplayerHome,
    subject: &Subject,
    event_id: &str,
    accepted_verdict: Option<AcceptedVerdict>,
) -> Result<(), String> {
    subject.validate()?;
    if !hex_id(event_id) {
        return Err("review: invalid evidence id".into());
    }
    let dir = home.root.join("reviews");
    std::fs::create_dir_all(&dir).map_err(|e| format!("review: evidence directory: {e}"))?;
    let mut evidence = serde_json::json!({"subject": subject, "review_event": event_id,
        "relay": home.config.relay_url, "reviewer": home.config.review.reviewers.get(&home.config.relay_url),
        "reject_at_or_above_ppm": home.config.review.reject_at_or_above_ppm});
    if let Some(accepted) = accepted_verdict {
        evidence["accepted_verdict"] = serde_json::to_value(accepted).map_err(|e| e.to_string())?;
    }
    let bytes = serde_json::to_vec(&evidence).map_err(|e| e.to_string())?;
    crate::durable::write_atomic(&dir, &dir.join(format!("{}.json", subject.event)), &bytes)
        .map_err(|e| format!("review: evidence write: {e}"))
}

/// How long `protect_job_view` reuses a recorded non-passing review state instead
/// of sending another request. Collect/accept never throttle.
#[cfg(feature = "wallet")]
const VIEW_REVIEW_THROTTLE_SECS: u64 = 30;

/// Agent-facing read boundary. Failed/unreviewed delivery payloads never enter an MCP
/// agent context. Review only the newest result from the awarded seller per read; other
/// results remain metadata-only. Acceptance still independently verifies the signed result.
///
/// `watcher_retry` is the result event whose throttled review the buyer delivery watcher still has
/// tries for. While it does, a recorded throttle for that event is reused rather than re-requested,
/// whenever the watcher's next try is due: the watcher owns the retry (its backoff and per-minute
/// budget), and a re-request from a read counts against the same per-key limit and restarts that
/// backoff. Without one (a settled job, a manual award, every try used) a throttle is reused for the
/// usual 30 s like any other failure.
#[cfg(feature = "wallet")]
pub async fn protect_job_view(
    home: &crate::home::MaxplayerHome,
    view: &mut crate::job_lifecycle::JobView,
    awarded_seller: Option<&str>,
    watcher_retry: Option<&str>,
) -> BTreeMap<String, String> {
    protect_job_view_with_scans(home, view, awarded_seller, watcher_retry).await.0
}

#[cfg(feature = "wallet")]
pub(crate) async fn protect_job_view_with_scans(
    home: &crate::home::MaxplayerHome,
    view: &mut crate::job_lifecycle::JobView,
    awarded_seller: Option<&str>,
    watcher_retry: Option<&str>,
) -> (BTreeMap<String, String>, Option<serde_json::Value>) {
    let mut states = BTreeMap::new();
    let keys = crate::home::read_secret_key_hex(home)
        .ok()
        .and_then(|s| nostr_sdk::Keys::parse(&s).ok());
    let scans = protected::snapshot(home, view).await;

    let mut attempted = false;
    for result in &mut view.results {
        let subject = Subject {
            offer: view.job_id.clone(),
            event: result.result_id.clone(),
            kind: JOB_RESULT_KIND,
            commit: result.commit_oid.clone(),
        };
        let enabled = home
            .config
            .review
            .enabled(JOB_RESULT_KIND, &result.seller_pubkey);
        if scans.is_none() && enabled == Ok(false) {
            states.insert(result.result_id.clone(), "disabled".into());
            continue;
        }
        let decision = if let Some(ref scans) = scans {
            // Status reads must not launch reviews or release unaccepted seller data.
            Err(protected::held_status(&scans[&result.result_id]))
        } else if !attempted && awarded_seller == Some(result.seller_pubkey.as_str()) {
            attempted = true;
            // A non-passing check that just ran (another get_job poll, or one still in
            // flight) is reused instead of re-run: a fresh request per poll burned the
            // reviewer's 10/minute budget and hung every read for the full wait. A
            // recorded "passed" is never reused here — content exposure always
            // re-verifies the signed review (collect and accept are unthrottled).
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let recent_failure = state::read(&home.root, &subject.event).ok().filter(|s| {
                s.subject == subject
                    && (s.state == "input_refused"
                        || (matches!(s.state.as_str(), "pending" | "error" | "policy_refused")
                            && now.saturating_sub(s.updated_unix) < VIEW_REVIEW_THROTTLE_SECS)
                        // A reviewer throttle the watcher will retry waits for the watcher.
                        || (s.state == "error"
                            && throttled(&s.detail)
                            && watcher_retry == Some(subject.event.as_str())))
            });
            if let Some(status) = recent_failure {
                Err(if status.state == "pending" {
                    "review: pending; a review request is already in flight — read get_job again \
                     shortly"
                        .to_string()
                } else {
                    status.detail
                })
            } else {
                match &keys {
                    Some(keys) => {
                        check_buyer_detailed(
                            home,
                            keys,
                            &subject,
                            &result.seller_pubkey,
                            result.private_evidence.as_ref(),
                            None,
                        )
                        .await
                    }
                    None => Err("review: local key unavailable".into()),
                }
            }
        } else {
            Err("review: delivery content withheld; collect the selected delivery to request its review".into())
        };
        match decision {
            Ok(Some(pass)) if !pass.unscreened_paths.is_empty() => {
                states.insert(result.result_id.clone(), "accepted_partial".into());
            }
            Ok(_) => {
                states.insert(result.result_id.clone(), "passed".into());
            }
            Err(error) => {
                states.insert(result.result_id.clone(), error);
                result.inline_answer = None;
                result.job_hash = None;
                result.seller_signature = None;
                result.repo = None;
                result.branch = None;
                result.harness = None;
                result.model = None;
                result.contribution = None;
                result.display_name = None;
            }
        }
    }
    // Accepted bind can itself contain the inline answer / repo strings. A prior acceptance
    // preserves payment recovery, not permission to expose unreviewed text to an agent.
    if let Some(bind) = &mut view.accepted {
        if !matches!(
            states.get(&bind.result_id).map(String::as_str),
            Some("passed" | "accepted_partial" | "disabled")
        ) {
            bind.inline_answer = None;
            bind.repo.clear();
            bind.branch.clear();
            bind.agent_used = None;
            bind.model_used = None;
            bind.contribution = None;
        }
    }
    (states, scans)
}
