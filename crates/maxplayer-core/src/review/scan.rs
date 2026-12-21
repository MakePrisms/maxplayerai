//! Delivery-scan/1. Keep protected verdicts out of result-indexed legacy queries.
use super::*;
use crate::reviewer::malware::{Inventory, MAX_PATHS};
use nostr_sdk::prelude::{Event, Keys, Kind, PublicKey};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum Profile {
    #[serde(rename = "av-only")]
    Only,
    #[serde(rename = "av-both")]
    Both,
}
impl Profile {
    pub fn tag(self) -> &'static str {
        match self {
            Self::Only => "av-only",
            Self::Both => "av-both",
        }
    }
    pub fn from_request(request: &Event) -> Option<Self> {
        let mut it = request
            .tags
            .iter()
            .map(|t| t.as_slice())
            .filter(|t| t.first().is_some_and(|s| s == "classifier"));
        let [_, profile, version] = it.next()? else {
            return None;
        };
        if version != "1" || it.next().is_some() {
            return None;
        }
        match profile.as_str() {
            "av-only" => Some(Self::Only),
            "av-both" => Some(Self::Both),
            _ => None,
        }
    }
    pub fn apply(self, draft: &mut EventDraft) -> Result<(), String> {
        let t = draft
            .tags
            .iter_mut()
            .find(|t| t.first() == Some("classifier"))
            .ok_or("invalid_request")?;
        *t = TagSpec::new(["classifier", self.tag(), "1"]);
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Generation {
    pub engine: String,
    pub definitions: u64,
    pub database_at: u64,
    pub checked_at: u64,
}
impl Generation {
    pub fn valid(&self, now: u64) -> bool {
        self.engine.len() <= 48
            && !self.engine.is_empty()
            && self
                .engine
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b))
            && self.definitions > 0
            && self.database_at <= self.checked_at
            && self.checked_at <= now
            && now - self.checked_at <= 86400
            && now - self.database_at <= 172800
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    ScannerDisabled,
    QueueFull,
    Unavailable,
    InvalidEvidence,
    Deadline,
    EngineLimit,
    ProviderFailure,
    StaleDefinitions,
    InvalidReply,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, tag = "status", rename_all = "snake_case")]
pub enum ResultStatus {
    Incomplete { reason: Reason },
    Detected,
    Clean { coverage: String },
    Unscanned { coverage: String },
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Proof {
    pub generation: Generation,
    pub scanned_at: u64,
    pub manifest: String,
    pub files: usize,
    pub bytes: u64,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Prompt {
    pub partial: bool,
    pub unsafe_probability: f64,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Verdict {
    pub schema: String,
    pub request: String,
    pub buyer: String,
    pub subject: Subject,
    pub profile: Profile,
    pub malware: ResultStatus,
    pub proof: Option<Proof>,
    pub prompt: Option<Prompt>,
}
impl Verdict {
    pub fn blocked(request: &Event, subject: &Subject, profile: Profile, code: &str) -> Self {
        let reason = match code {
            "scanner_disabled" => Reason::ScannerDisabled,
            "queue_full" => Reason::QueueFull,
            "input_unavailable" | "scanner_unavailable" => Reason::Unavailable,
            "deadline" => Reason::Deadline,
            "engine_limit" => Reason::EngineLimit,
            "provider_failure" => Reason::ProviderFailure,
            "stale_definitions" => Reason::StaleDefinitions,
            "invalid_reply" => Reason::InvalidReply,
            _ => Reason::InvalidEvidence,
        };
        Self {
            schema: "delivery-scan/1".into(),
            request: request.id.to_hex(),
            buyer: request.pubkey.to_hex(),
            subject: subject.clone(),
            profile,
            malware: ResultStatus::Incomplete { reason },
            proof: None,
            prompt: None,
        }
    }
    fn tags(request: &Event) -> Vec<TagSpec> {
        let mut tags = vec![
            TagSpec::new(["t", MAXPLAYER_TAG]),
            TagSpec::new(["v", PROTOCOL_VERSION]),
            TagSpec::new(["e", &request.id.to_hex(), "", "reply"]),
        ];
        if private::is_private(request) {
            tags.push(TagSpec::new(["visibility", "private"]));
        }
        tags
    }
    pub fn sign(&self, keys: &Keys, request: &Event) -> Result<Event, String> {
        let content = serde_json::to_string(self).map_err(|_| "invalid_response")?;
        if content.len() > MAX_REVIEW_BYTES {
            return Err("invalid_response".into());
        }
        let draft = EventDraft::new(REVIEW_KIND, Self::tags(request), content);
        crate::gateway::nostr::event_builder(&draft)
            .map_err(|_| "invalid_response")?
            .sign_with_keys(keys)
            .map_err(|_| "signing_failed".into())
    }
    /// Authenticate the envelope and exact request before interpreting status.
    pub fn verify(
        event: &Event,
        request: &Event,
        reviewer: &PublicKey,
        subject: &Subject,
        profile: Profile,
    ) -> Result<Self, String> {
        let tags = Self::tags(request);
        if event.kind != Kind::Custom(REVIEW_KIND)
            || &event.pubkey != reviewer
            || event.content.len() > MAX_REVIEW_BYTES
            || !event
                .tags
                .iter()
                .map(|t| t.as_slice())
                .eq(tags.iter().map(|t| t.0.as_slice()))
            || event.verify().is_err()
            || request.verify().is_err()
            || Profile::from_request(request) != Some(profile)
            || crate::reviewer::validate_request_content(request, reviewer)? != *subject
        {
            return Err("invalid_response".into());
        }
        let v: Self = serde_json::from_str(&event.content).map_err(|_| "invalid_response")?;
        if v.schema != "delivery-scan/1"
            || v.request != request.id.to_hex()
            || v.buyer != request.pubkey.to_hex()
            || v.subject != *subject
            || v.profile != profile
        {
            return Err("invalid_response".into());
        }
        Ok(v)
    }
    /// Only positive proof is eligible for settlement. A missing response,
    /// error, or detection cannot become a user-approvable gap.
    pub fn check_inventory(&self, inventory: &Inventory, now: u64) -> Result<usize, String> {
        let proof = self.proof.as_ref().ok_or("missing_proof")?;
        if proof.scanned_at > now.saturating_add(60)
            || now.saturating_sub(proof.scanned_at) > 900
            || !proof.generation.valid(proof.scanned_at)
            || proof.manifest != inventory.digest()
            || proof.files != inventory.files()
            || proof.bytes != inventory.bytes()
            || proof.files > MAX_PATHS
        {
            return Err("invalid_proof".into());
        }
        let (coverage, gap) = match &self.malware {
            ResultStatus::Clean { coverage } => (coverage, false),
            ResultStatus::Unscanned { coverage } => (coverage, true),
            _ => return Err("blocked".into()),
        };
        if !inventory.matches_coverage(coverage) || gap != coverage.bytes().any(|c| c != b'0') {
            return Err("invalid_coverage".into());
        }
        match (&self.prompt, self.profile) {
            (None, Profile::Only) => (),
            (Some(p), Profile::Both)
                if (0.0..=1.0).contains(&p.unsafe_probability) && (!gap || p.partial) =>
            {
                ()
            }
            _ => return Err("invalid_prompt".into()),
        }
        Ok(coverage.bytes().filter(|&c| c == b'0').count())
    }
}
