use std::fmt;

use serde::{Deserialize, Serialize};

use crate::delivery::{CommitOid, DeliveryError, GitDelivery};

pub const MAXPLAYER_TAG: &str = "maxplayer";
// maxplayer protocol version. maxplayer events occupy a dedicated kind block, so a parser only ever
// matches maxplayer's own events.
pub const PROTOCOL_VERSION: &str = "1";

/// The offer's payment-mode PARAMETER name: `["param", "payment", "none"]` (§1.1). The offer states
/// it as a `param` because that is where the offer's request family already lives.
pub const PAYMENT_PARAM: &str = "payment";
/// The claim's payment-mode TAG name: `["payment", "none"]` (§1.1). The claim states it as a bare
/// filterable tag because the buyer's award filter reads the CLAIM, and §6.2 admits only filterable
/// tags there.
pub const PAYMENT_TAG: &str = "payment";
/// The one spelling of "this trade has no payment leg", on every surface.
pub const PAYMENT_NONE: &str = "none";

/// How a job settles. **One enum, two spellings of the same word, three surfaces** (§1.1): the
/// offer's `["param","payment","none"]`, the claim's `["payment","none"]`, and the seat's
/// `["takes_payment","none"]`.
///
/// ⛔ **ABSENT ON THE WIRE ⇒ [`PaymentMode::Sat`], and that direction is load-bearing.** Every event
/// on the wire today carries no such tag, so a stripped, dropped or pre-upgrade tag reads as *paid*
/// — the status quo, which the money gates already refuse to run for free. The opposite default
/// would let a tag-dropping relay or an older signer silently turn a paid job into a free one. It is
/// also why the free lane ships with NO `PROTOCOL_VERSION` bump: a v1 reader that never learns the
/// tag keeps parsing free events and refuses to act on them, which is the behaviour we want from an
/// un-upgraded peer.
///
/// ⛔ **Mode is NEVER inferred.** Not from `amount == 0`, not from `rate_sats == 0`, not from a
/// missing `creq`. Every buyer has a default mint resolved for it whether it meant to or not
/// (`MaxplayerConfig::default_mint`), and `rate 0` means "any amount ≥ 0" rather than "I take
/// nothing" — so each of those would read a mode nobody published. It is read from one tag on each
/// side, and the **both-ends rule** (§2.0) requires the buyer-signed OFFER and the seller-signed
/// CLAIM to agree before the free path is entered.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PaymentMode {
    /// A priced job: the seller quotes a NUT-18 `creq` and the buyer pays it. The default in every
    /// direction — on the wire, in serde, and for a reader that does not understand the tag.
    #[default]
    Sat,
    /// A free job: no payment leg exists at all. This is NOT "a payment of zero" — §11.6's dust rule
    /// stays intact precisely because a free job never presents an amount to it.
    None,
}

impl PaymentMode {
    /// The wire word for this mode. Only [`PaymentMode::None`] is ever EMITTED; `Sat` is stated by
    /// absence, so an unmodified offer stays byte-identical to one posted before this existed.
    pub fn as_wire(self) -> &'static str {
        match self {
            Self::Sat => "sat",
            Self::None => PAYMENT_NONE,
        }
    }

    /// Whether this is the FREE mode. Named rather than compared inline so no call site has to write
    /// `== PaymentMode::None` next to an `Option::None` and hope the reader keeps them apart.
    pub fn is_free(self) -> bool {
        matches!(self, Self::None)
    }

    /// Read the mode off an OFFER's tags: `["param", "payment", "none"]`. Anything else — absent,
    /// blank, or an unrecognized value — is [`PaymentMode::Sat`], fail-closed.
    pub fn from_offer_tags(tags: &[TagSpec]) -> Self {
        Self::from_wire(param_value(tags, PAYMENT_PARAM))
    }

    /// Read the mode off a CLAIM's tags: `["payment", "none"]`. Same fail-closed default.
    pub fn from_claim_tags(tags: &[TagSpec]) -> Self {
        Self::from_wire(first_tag_value(tags, PAYMENT_TAG))
    }

    fn from_wire(stated: Option<&str>) -> Self {
        match stated.map(str::trim) {
            Some(PAYMENT_NONE) => Self::None,
            _ => Self::Sat,
        }
    }
}

impl fmt::Display for PaymentMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_wire())
    }
}

/// What a CLAIM says about payment, as ONE argument so the two statements cannot both be made and
/// cannot both be omitted (§2.2).
///
/// A type rather than a `(Option<&str>, PaymentMode)` pair on purpose: a free claim carrying a
/// `creq`, or a priced claim carrying none, is refused by the buyer at §2.3 — so an emitter able to
/// express either shape could only produce claims nobody will award. Here neither shape exists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClaimPayment<'a> {
    /// A priced claim: carries the seller-authored NUT-18 request as `["creq", …]` and NO
    /// `["payment", …]` tag (absent ⇒ `sat`).
    Sat(&'a str),
    /// A free claim: carries `["payment","none"]` and NO `creq`. Encoding a zero-amount `creq`
    /// instead would put an unpayable invoice on the wire that reads as an invoice to every
    /// un-upgraded buyer — the exact ambiguity the mode tag exists to remove.
    None,
}

impl<'a> ClaimPayment<'a> {
    pub fn mode(self) -> PaymentMode {
        match self {
            Self::Sat(_) => PaymentMode::Sat,
            Self::None => PaymentMode::None,
        }
    }

    pub fn creq(self) -> Option<&'a str> {
        match self {
            Self::Sat(creq) => Some(creq),
            Self::None => None,
        }
    }
}

// All kind NUMBERS live in `crate::kinds` (the one registry); re-exported here so the historical
// `gateway::JOB_*_KIND` paths keep resolving.
pub use crate::kinds::{
    JOB_ACCEPT_KIND, JOB_AWARD_KIND, JOB_CLAIM_KIND, JOB_FEEDBACK_KIND, JOB_OFFER_KIND,
    JOB_RECEIPT_KIND, JOB_REJECT_KIND, JOB_RESULT_KIND,
};

/// One cap and sanitizer for untrusted, human-readable text that reaches a bare log/event line.
/// Strips Cc controls and invisible Unicode format characters (bidi/zero-width/line separators,
/// annotation and tag-block controls), keeping the guarantee single-line and bounded.
pub const LOG_SAFE_TEXT_CAP: usize = 64;

pub fn log_safe_text(raw: &str) -> String {
    raw.chars()
        .filter(|c| !c.is_control() && !is_invisible_format(*c))
        .take(LOG_SAFE_TEXT_CAP)
        .collect()
}

pub(crate) fn is_invisible_format(c: char) -> bool {
    matches!(c, '\u{00AD}' | '\u{061C}' | '\u{180E}' | '\u{200B}'..='\u{200F}'
        | '\u{202A}'..='\u{202E}' | '\u{2028}' | '\u{2029}' | '\u{2060}'..='\u{2064}'
        | '\u{2066}'..='\u{206F}' | '\u{FEFF}' | '\u{FFF9}'..='\u{FFFB}'
        | '\u{1D173}'..='\u{1D17A}' | '\u{E0001}' | '\u{E0020}'..='\u{E007F}')
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagSpec(pub Vec<String>);

impl TagSpec {
    pub fn new<const N: usize>(values: [&str; N]) -> Self {
        Self(values.into_iter().map(str::to_owned).collect())
    }

    pub fn first(&self) -> Option<&str> {
        self.0.first().map(String::as_str)
    }

    pub fn value(&self) -> Option<&str> {
        self.0.get(1).map(String::as_str)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventDraft {
    pub kind: u16,
    pub tags: Vec<TagSpec>,
    pub content: String,
}

impl EventDraft {
    pub fn new(kind: u16, tags: Vec<TagSpec>, content: impl Into<String>) -> Self {
        Self {
            kind,
            tags,
            content: content.into(),
        }
    }
}

/// Param name for the buyer's accepted delivery modes, emitted as
/// `["param", "accepts-delivery", <mode>, …]` on the OFFER.
///
/// ABSENT MEANS GIT-ONLY. A buyer that never heard of inline delivery emits no tag, so a seller
/// reading the offer cannot conclude it may answer inline, and every offer posted before this
/// existed stays byte-identical. The declaration is therefore fail-closed by construction: a seller
/// sends inline only where the buyer said, on the signed offer, that it can read one.
pub const ACCEPTS_DELIVERY_PARAM: &str = "accepts-delivery";

/// Param name for the checks environment a contribution base declares (#707), emitted as
/// `["param", "checks-env", <nix-flake|container-image>]` on the OFFER.
///
/// The buyer daemon sets it itself, from `.maxplayer/checks.toml` at the pinned base it already
/// fetches at post time; nobody types it. A seat that cannot serve a declared checks environment
/// (every host-delivery seat since RC3-01) skips the offer BEFORE claiming instead of refusing it
/// after the award. Absent means no declaration. The tag only saves a wasted award: a missing or
/// wrong tag still ends in the seat's post-award refusal, never in provisioning.
pub const CHECKS_ENV_PARAM: &str = "checks-env";

/// The declared checks environment an offer states, if any (`["param","checks-env", …]`).
pub fn checks_env_param(tags: &[TagSpec]) -> Option<String> {
    stated(param_value(tags, CHECKS_ENV_PARAM))
}

/// Wire label for git delivery — a tree pushed to a remote, named by repo/branch/commit.
pub const DELIVERY_MODE_GIT: &str = "git";

/// Wire label for inline delivery — the answer carried in the result event's own content.
pub const DELIVERY_MODE_INLINE: &str = "inline";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OfferDraft {
    pub task: String,
    pub output: String,
    pub amount_sats: u64,
    pub deadline_unix: u64,
    pub seller_pubkey: Option<String>,
    /// The harness this job asks for, as `["param", "agent", …]`. `None` (or `"any"`) ⇒ no
    /// preference: any seller may claim and run it on whichever harness it prefers.
    pub requested_agent: Option<String>,
    /// The harness FAMILY this job asks for (#897), as
    /// `["param", "harness_family", …]`. `None` ⇒ no preference.
    pub requested_harness_family: Option<String>,
    /// The model this job asks for (#897), as `["param", "harness_model", …]`. `None` ⇒ no
    /// preference. Only meaningful paired with `requested_agent` — the preset is the only axis
    /// dispatch reads — and a model without one refuses every claim.
    pub requested_model: Option<String>,
    /// Capability tokens this job REQUIRES (#897), as `["param", "capability", …]`. Empty ⇒ no
    /// requirement, and no tag is emitted, so an offer that requires nothing stays byte-identical to
    /// one posted before capability requests existed.
    pub required_capabilities: Vec<String>,
    /// How this job settles (§1.1). [`PaymentMode::Sat`] — the default — emits NO tag at all, so a
    /// priced offer stays byte-identical to one built before the free lane existed.
    pub payment_mode: PaymentMode,
    /// Delivery modes this buyer can READ, as `["param", "accepts-delivery", …]`. Empty ⇒ no tag,
    /// which every reader must treat as git-only — see [`ACCEPTS_DELIVERY_PARAM`].
    pub accepts_delivery: Vec<String>,
    /// The checks environment the pinned contribution base declares (#707), as
    /// `["param", "checks-env", …]`. `None` ⇒ no tag. Set by the posting path from the base it
    /// fetched, never by the caller.
    pub checks_env: Option<String>,
}

impl OfferDraft {
    pub fn new(
        task: impl Into<String>,
        output: impl Into<String>,
        amount_sats: u64,
        deadline_unix: u64,
        seller_pubkey: impl Into<String>,
    ) -> Self {
        Self {
            task: task.into(),
            output: output.into(),
            amount_sats,
            deadline_unix,
            seller_pubkey: Some(seller_pubkey.into()),
            requested_agent: None,
            requested_harness_family: None,
            requested_model: None,
            required_capabilities: Vec::new(),
            payment_mode: PaymentMode::Sat,
            accepts_delivery: Vec::new(),
            checks_env: None,
        }
    }

    pub fn untargeted(
        task: impl Into<String>,
        output: impl Into<String>,
        amount_sats: u64,
        deadline_unix: u64,
    ) -> Self {
        Self {
            task: task.into(),
            output: output.into(),
            amount_sats,
            deadline_unix,
            seller_pubkey: None,
            requested_agent: None,
            requested_harness_family: None,
            requested_model: None,
            required_capabilities: Vec::new(),
            payment_mode: PaymentMode::Sat,
            accepts_delivery: Vec::new(),
            checks_env: None,
        }
    }

    /// State how this job settles (§1.1). Defaults to [`PaymentMode::Sat`], which emits no tag —
    /// so the free lane is opt-in per offer on the WIRE, not only in a predicate.
    pub fn with_payment_mode(mut self, payment_mode: PaymentMode) -> Self {
        self.payment_mode = payment_mode;
        self
    }

    /// Request a specific harness for this job. A canonicalised-away value (`any`, blank) records
    /// no request, so "no preference" has exactly one representation on the wire.
    pub fn requesting_agent(mut self, requested_agent: Option<&str>) -> Self {
        self.requested_agent = crate::seller_agents::normalize_request(requested_agent);
        self
    }

    /// Request a harness family, a model, and/or a set of capability tokens for this job (#897).
    ///
    /// All three axes take ONE builder because they are ONE request: they travel together and are
    /// judged together.
    ///
    /// ⚠ The PRESET is not one of them — it is set by [`Self::requesting_agent`]. A model needs the
    /// preset, so a caller requesting a model through this builder alone builds an offer no claim can
    /// satisfy. That is the fail-closed direction and the posting path refuses it before signing, but
    /// it is the one pairing this signature cannot make obvious.
    ///
    /// Blank and all-whitespace values state nothing and are dropped, so "no requirement" has one
    /// representation on the wire — the same "stated or absent" contract the seat-side readers apply
    /// (`docs/protocol-v1.md` §4.5.2). Tokens are de-duplicated for the same reason: two spellings of
    /// one requirement would put a set on the wire that no seat's advertisement is shaped like.
    ///
    /// Vocabulary is NOT checked here, and the PAIRING rules are not enforced here either. This
    /// builds what it is told to build; the vocabulary gate is
    /// [`crate::capability::validate_capability_request`], run by the posting path before an event is
    /// signed, and the pairing rules are the award predicate's — it refuses a model with no preset,
    /// and a family contradicting the preset, rather than ignoring either. That is the fail-closed
    /// backstop, and it also covers offers this code never built.
    ///
    /// Owning no copy of those rules is why this builder needed no change when the model's anchor
    /// moved from the family to the preset (#897 review).
    pub fn requiring_capability(
        mut self,
        requested_harness_family: Option<&str>,
        requested_model: Option<&str>,
        required_capabilities: &[String],
    ) -> Self {
        self.requested_harness_family = requested_harness_family
            .map(str::trim)
            .filter(|family| !family.is_empty())
            .map(str::to_owned);
        self.requested_model = requested_model
            .map(str::trim)
            .filter(|model| !model.is_empty())
            .map(str::to_owned);
        let mut tokens: Vec<String> = Vec::new();
        for token in required_capabilities {
            let stated = token.trim();
            if stated.is_empty() || tokens.iter().any(|kept| kept == stated) {
                continue;
            }
            tokens.push(stated.to_owned());
        }
        self.required_capabilities = tokens;
        self
    }

    /// State the checks environment the pinned contribution base declares (#707).
    pub fn declaring_checks_env(mut self, env_kind: Option<crate::checks::EnvKind>) -> Self {
        self.checks_env = env_kind.map(|kind| kind.as_str().to_owned());
        self
    }

    /// Declare the delivery modes this buyer can read. Values are trimmed and de-duplicated;
    /// an empty result emits no tag, which every reader treats as git-only.
    pub fn accepting_delivery<I, V>(mut self, modes: I) -> Self
    where
        I: IntoIterator<Item = V>,
        V: AsRef<str>,
    {
        let mut kept: Vec<String> = Vec::new();
        for mode in modes {
            let stated = mode.as_ref().trim();
            if stated.is_empty() || kept.iter().any(|seen| seen == stated) {
                continue;
            }
            kept.push(stated.to_owned());
        }
        self.accepts_delivery = kept;
        self
    }

    pub fn to_event_draft(&self) -> EventDraft {
        // The offer does not name a mint — the seller authors the accepted mint(s) in its claim
        // `creq`, so there is no `["mint", …]` tag here.
        let mut tags = vec![
            TagSpec::new(["i", &self.task]),
            TagSpec::new(["output", &self.output]),
            TagSpec::new(["amount", &self.amount_sats.to_string(), "sat"]),
            TagSpec::new(["param", "deadline", &self.deadline_unix.to_string()]),
        ];
        if let Some(requested_agent) = &self.requested_agent {
            tags.push(TagSpec::new([
                "param",
                crate::seller_agents::AGENT_PARAM,
                requested_agent,
            ]));
        }
        // #897 capability request. Both arms are conditional, so an offer that requests nothing emits
        // no tag and is byte-identical to one posted before this existed — filtering is opt-in per
        // offer, and that identity is what makes it opt-in on the wire rather than only in the
        // predicate.
        if let Some(requested_harness_family) = &self.requested_harness_family {
            tags.push(TagSpec::new([
                "param",
                crate::heartbeat::HARNESS_FAMILY_PARAM,
                requested_harness_family,
            ]));
        }
        if let Some(requested_model) = &self.requested_model {
            tags.push(TagSpec::new([
                "param",
                crate::heartbeat::HARNESS_MODEL_PARAM,
                requested_model,
            ]));
        }
        if !self.required_capabilities.is_empty() {
            let mut values = vec!["param".to_owned(), crate::heartbeat::CAPABILITY_PARAM.to_owned()];
            values.extend(self.required_capabilities.iter().cloned());
            tags.push(TagSpec(values));
        }
        // The accepted-delivery declaration, emitted ONLY when the buyer names a mode, for the
        // same reason as the two blocks above: an offer that declares nothing stays byte-identical
        // to one posted before inline delivery existed, and a seller reading it sees git-only.
        if !self.accepts_delivery.is_empty() {
            let mut values = vec!["param".to_owned(), ACCEPTS_DELIVERY_PARAM.to_owned()];
            values.extend(self.accepts_delivery.iter().cloned());
            tags.push(TagSpec(values));
        }
        // §1.1 — the payment-mode param, emitted ONLY for the free mode. `Sat` states itself by
        // absence, for the same reason the #897 capability request does above: a priced offer stays
        // byte-identical to one posted before this existed, so the free lane is opt-in on the wire.
        if self.payment_mode.is_free() {
            tags.push(TagSpec::new(["param", PAYMENT_PARAM, PAYMENT_NONE]));
        }
        // #707 — emitted only when the base declares checks, so every other offer stays
        // byte-identical to one posted before the tag existed.
        if let Some(checks_env) = &self.checks_env {
            tags.push(TagSpec::new(["param", CHECKS_ENV_PARAM, checks_env]));
        }
        if let Some(seller_pubkey) = &self.seller_pubkey {
            tags.push(TagSpec::new(["p", seller_pubkey]));
        }
        tags.push(maxplayer_tag());
        tags.push(version_tag());

        EventDraft::new(JOB_OFFER_KIND, tags, "")
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ParsedOffer {
    pub task: String,
    pub output: String,
    pub amount: u64,
    pub unit: String,
    pub deadline_unix: u64,
    pub seller_pubkey: Option<String>,
    /// The harness this job requested, canonicalised. `None` ⇒ no preference (the parameter was
    /// absent, blank, or the explicit `any`).
    pub requested_agent: Option<String>,
    /// The harness FAMILY this job requested (#897). `None` ⇒ no preference (absent or blank).
    pub requested_harness_family: Option<String>,
    /// The model this job requested (#897). `None` ⇒ no preference. Refused rather than ignored when
    /// it arrives without `requested_agent`.
    pub requested_model: Option<String>,
    /// Capability tokens this job requires (#897). Empty ⇒ no requirement.
    pub required_capabilities: Vec<String>,
    /// How this job settles (§1.1), read from `["param","payment", …]`. Absent ⇒
    /// [`PaymentMode::Sat`] — an old-format offer is still read as PAID, which is the fail-closed
    /// direction and the reason there is no version bump.
    #[serde(default)]
    pub payment_mode: PaymentMode,
    /// Delivery modes this buyer declared it can READ, from
    /// `["param","accepts-delivery", …]`. Empty ⇒ git only — see [`ACCEPTS_DELIVERY_PARAM`].
    /// `serde(default)` so an offer stored before this existed loads as git-only, which is the
    /// fail-closed direction and the reason there is no version bump.
    #[serde(default)]
    pub accepts_delivery: Vec<String>,
}

impl ParsedOffer {
    pub fn is_targeted(&self) -> bool {
        self.seller_pubkey.is_some()
    }

    /// True when this buyer said it can read an inline answer. A seller MUST gate on this before
    /// it delivers one: a buyer that never declared the mode cannot verify or materialize it.
    pub fn accepts_inline_delivery(&self) -> bool {
        self.accepts_delivery
            .iter()
            .any(|mode| mode == DELIVERY_MODE_INLINE)
    }

    pub fn seller_matches(&self, seller_pubkey: &str) -> bool {
        match self.seller_pubkey.as_deref() {
            Some(target) => target == seller_pubkey,
            None => true,
        }
    }

    pub fn assert_seller_matches(&self, seller_pubkey: &str) -> Result<(), TargetingError> {
        match self.seller_pubkey.as_deref() {
            Some(target) if target != seller_pubkey => Err(TargetingError {
                expected: target.to_owned(),
                actual: seller_pubkey.to_owned(),
            }),
            _ => Ok(()),
        }
    }
}

pub fn is_targeted(offer: &ParsedOffer) -> bool {
    offer.is_targeted()
}

pub fn assert_seller_matches(
    offer: &ParsedOffer,
    seller_pubkey: &str,
) -> Result<(), TargetingError> {
    offer.assert_seller_matches(seller_pubkey)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TargetingError {
    pub expected: String,
    pub actual: String,
}

impl fmt::Display for TargetingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "offer targets seller {}, not {}",
            self.expected, self.actual
        )
    }
}

impl std::error::Error for TargetingError {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OfferParseError {
    WrongKind(u16),
    MissingTag(&'static str),
    InvalidAmount(String),
    InvalidDeadline(String),
    UnsupportedUnit(String),
    UnsupportedVersion(String),
    MissingMaxplayerTag,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GitResultParseError {
    WrongKind(u16),
    MissingTag(&'static str),
    /// Namespace guard: a result event without the `["t","maxplayer"]` tag.
    MissingMaxplayerTag,
    UnsupportedDelivery(String),
    InvalidDelivery(DeliveryError),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BoundGitDeliveryError {
    WrongOfferKind(u16),
    MissingOfferTag(&'static str),
    UnsupportedOfferDelivery(String),
    Result(GitResultParseError),
    TargetMismatch,
}

impl fmt::Display for BoundGitDeliveryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WrongOfferKind(kind) => write!(f, "expected kind {JOB_OFFER_KIND}, got {kind}"),
            Self::MissingOfferTag(tag) => write!(f, "missing required git offer tag {tag}"),
            Self::UnsupportedOfferDelivery(delivery) => {
                write!(f, "unsupported offer delivery {delivery:?}")
            }
            Self::Result(error) => error.fmt(f),
            Self::TargetMismatch => {
                f.write_str("git result repository or branch does not match the offer")
            }
        }
    }
}

impl std::error::Error for BoundGitDeliveryError {}

impl fmt::Display for GitResultParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WrongKind(kind) => write!(f, "expected kind {JOB_RESULT_KIND}, got {kind}"),
            Self::MissingTag(tag) => write!(f, "missing required git result tag {tag}"),
            Self::MissingMaxplayerTag => write!(f, "missing t=maxplayer tag"),
            Self::UnsupportedDelivery(delivery) => {
                write!(f, "unsupported result delivery {delivery:?}")
            }
            Self::InvalidDelivery(error) => write!(f, "invalid git result delivery: {error}"),
        }
    }
}

impl std::error::Error for GitResultParseError {}

impl fmt::Display for OfferParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WrongKind(kind) => write!(f, "expected kind {JOB_OFFER_KIND}, got {kind}"),
            Self::MissingTag(tag) => write!(f, "missing required tag {tag}"),
            Self::InvalidAmount(value) => write!(f, "invalid amount tag value {value:?}"),
            Self::InvalidDeadline(value) => write!(f, "invalid deadline tag value {value:?}"),
            Self::UnsupportedUnit(unit) => write!(f, "unsupported amount unit {unit:?}"),
            Self::UnsupportedVersion(version) => write!(f, "unsupported maxplayer version {version:?}"),
            Self::MissingMaxplayerTag => write!(f, "missing t=maxplayer tag"),
        }
    }
}

impl std::error::Error for OfferParseError {}

pub fn parse_offer(event: &EventDraft) -> Result<ParsedOffer, OfferParseError> {
    if event.kind != JOB_OFFER_KIND {
        return Err(OfferParseError::WrongKind(event.kind));
    }
    if !has_tag_value(&event.tags, "t", MAXPLAYER_TAG) {
        return Err(OfferParseError::MissingMaxplayerTag);
    }
    let version = first_tag_value(&event.tags, "v").ok_or(OfferParseError::MissingTag("v"))?;
    if version != PROTOCOL_VERSION && version != "2" {
        return Err(OfferParseError::UnsupportedVersion(version.to_owned()));
    }

    let amount_tag =
        first_tag(&event.tags, "amount").ok_or(OfferParseError::MissingTag("amount"))?;
    let amount_value = amount_tag
        .0
        .get(1)
        .ok_or(OfferParseError::MissingTag("amount"))?;
    let unit = amount_tag
        .0
        .get(2)
        .ok_or(OfferParseError::MissingTag("amount unit"))?;
    if unit != "sat" {
        return Err(OfferParseError::UnsupportedUnit(unit.clone()));
    }
    let amount = amount_value
        .parse()
        .map_err(|_| OfferParseError::InvalidAmount(amount_value.clone()))?;

    let deadline = event
        .tags
        .iter()
        .find(|tag| {
            tag.0.first().map(String::as_str) == Some("param")
                && tag.0.get(1).map(String::as_str) == Some("deadline")
        })
        .and_then(|tag| tag.0.get(2))
        .ok_or(OfferParseError::MissingTag("param deadline"))?;
    let deadline_unix = deadline
        .parse()
        .map_err(|_| OfferParseError::InvalidDeadline(deadline.clone()))?;

    Ok(ParsedOffer {
        task: first_tag_value(&event.tags, "i")
            .ok_or(OfferParseError::MissingTag("i"))?
            .to_owned(),
        output: first_tag_value(&event.tags, "output")
            .ok_or(OfferParseError::MissingTag("output"))?
            .to_owned(),
        amount,
        unit: unit.clone(),
        deadline_unix,
        seller_pubkey: first_tag_value(&event.tags, "p").map(str::to_owned),
        requested_agent: crate::seller_agents::normalize_request(param_value(
            &event.tags,
            crate::seller_agents::AGENT_PARAM,
        )),
        // #897. Trimmed to the same "stated or absent" contract the seat-side readers apply, so a
        // padded `" codex "` cannot become a request no seat's advertisement can equal. The
        // vocabulary is NOT enforced here: an out-of-vocabulary value is unmatchable by construction
        // and refusing the whole offer at parse would make one bad param hide an otherwise readable
        // offer from every reader, including the ones that only want its price.
        requested_harness_family: stated(param_value(
            &event.tags,
            crate::heartbeat::HARNESS_FAMILY_PARAM,
        )),
        requested_model: stated(param_value(
            &event.tags,
            crate::heartbeat::HARNESS_MODEL_PARAM,
        )),
        required_capabilities: param_values(&event.tags, crate::heartbeat::CAPABILITY_PARAM),
        accepts_delivery: param_values(&event.tags, ACCEPTS_DELIVERY_PARAM),
        // §1.1. Absent ⇒ `Sat`, so every offer already on the wire keeps parsing as PAID. The
        // `amount` tag above is deliberately untouched: a free offer still carries
        // `["amount","0","sat"]`, and `payment=none` is what makes that `0` mean "no payment leg
        // exists" rather than "a payment of zero" (which §11.6 forbids).
        payment_mode: PaymentMode::from_offer_tags(&event.tags),
    })
}

/// Read a `["param", <name>, <value>]` parameter off an event's tags.
fn param_value<'a>(tags: &'a [TagSpec], name: &str) -> Option<&'a str> {
    tags.iter()
        .find(|tag| {
            tag.0.first().map(String::as_str) == Some("param")
                && tag.0.get(1).map(String::as_str) == Some(name)
        })
        .and_then(|tag| tag.0.get(2))
        .map(String::as_str)
}

/// One wire value normalized to the "stated or absent" contract (`docs/protocol-v1.md` §4.5.2):
/// trimmed, and absent when nothing survives.
///
/// The emitters here already trim, so this only matters for tags written by someone else — which is
/// every tag a reader ever sees. An all-whitespace value read raw would become a request no operator
/// typed and no seat can match, and for the filterable fields it decides awards.
fn stated(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|stated| !stated.is_empty())
        .map(str::to_owned)
}

/// Read a multi-value `["param", <name>, <v1>, <v2>, …]` parameter off an event's tags.
///
/// Values from index 2 onward, [`stated`]-normalized and de-duplicated. Absent ⇒ empty, which never
/// constrains anything: an empty requirement passes every claim.
///
/// Takes the FIRST matching tag only, matching [`param_value`]. A second `["param", <name>, …]` tag
/// is therefore ignored rather than merged — deliberately, because merging would let a writer grow a
/// buyer's requirement set across tags in a shape no emitter here produces, and the offer is signed:
/// the conservative read of an ambiguous request is the one the buyer can be shown.
fn param_values(tags: &[TagSpec], name: &str) -> Vec<String> {
    let Some(tag) = tags.iter().find(|tag| {
        tag.0.first().map(String::as_str) == Some("param")
            && tag.0.get(1).map(String::as_str) == Some(name)
    }) else {
        return Vec::new();
    };
    let mut values: Vec<String> = Vec::new();
    for value in tag.0.iter().skip(2) {
        let Some(stated) = stated(Some(value)) else { continue };
        if !values.contains(&stated) {
            values.push(stated);
        }
    }
    values
}

/// Parses the buyer-visible git delivery fields carried by a result event.
pub fn parse_git_result_delivery(event: &EventDraft) -> Result<GitDelivery, GitResultParseError> {
    if event.kind != JOB_RESULT_KIND {
        return Err(GitResultParseError::WrongKind(event.kind));
    }
    // Namespace guard: reject a foreign event squatting the result kind before reading any
    // delivery field.
    if !has_tag_value(&event.tags, "t", MAXPLAYER_TAG) {
        return Err(GitResultParseError::MissingMaxplayerTag);
    }
    let delivery = first_tag_value(&event.tags, "delivery")
        .ok_or(GitResultParseError::MissingTag("delivery"))?;
    if delivery != "git" {
        return Err(GitResultParseError::UnsupportedDelivery(
            delivery.to_owned(),
        ));
    }
    let repo =
        first_tag_value(&event.tags, "repo").ok_or(GitResultParseError::MissingTag("repo"))?;
    let branch =
        first_tag_value(&event.tags, "branch").ok_or(GitResultParseError::MissingTag("branch"))?;
    let commit =
        first_tag_value(&event.tags, "commit").ok_or(GitResultParseError::MissingTag("commit"))?;
    let commit_oid = CommitOid::parse(commit).map_err(GitResultParseError::InvalidDelivery)?;
    GitDelivery::new(repo, branch, commit_oid).map_err(GitResultParseError::InvalidDelivery)
}

/// Parses a result only when it targets the repository and branch named by the offer.
pub fn parse_bound_git_delivery(
    offer: &EventDraft,
    result: &EventDraft,
) -> Result<GitDelivery, BoundGitDeliveryError> {
    if offer.kind != JOB_OFFER_KIND {
        return Err(BoundGitDeliveryError::WrongOfferKind(offer.kind));
    }
    let delivery = first_tag_value(&offer.tags, "delivery")
        .ok_or(BoundGitDeliveryError::MissingOfferTag("delivery"))?;
    if delivery != "git" {
        return Err(BoundGitDeliveryError::UnsupportedOfferDelivery(
            delivery.to_owned(),
        ));
    }
    let offer_repo = first_tag_value(&offer.tags, "repo")
        .ok_or(BoundGitDeliveryError::MissingOfferTag("repo"))?;
    let offer_branch = first_tag_value(&offer.tags, "branch")
        .ok_or(BoundGitDeliveryError::MissingOfferTag("branch"))?;
    let delivery = parse_git_result_delivery(result).map_err(BoundGitDeliveryError::Result)?;
    if delivery.repo() != offer_repo || delivery.branch() != offer_branch {
        return Err(BoundGitDeliveryError::TargetMismatch);
    }
    Ok(delivery)
}

/// Kind-claim CLAIM draft (`status=processing`). The claim carries the seller-authored
/// NUT-18 payment request as a `["creq", "creqA…"]` tag — the claim *is*
/// the invoice. Build `creq` with [`creq::build_seller_creq`]; buyers read it back with
/// [`creq::parse_creq`].
///
/// A FREE claim ([`ClaimPayment::None`], §2.2) carries `["payment","none"]` and no `creq` at all —
/// the two are mutually exclusive by the type, so this cannot emit both or neither.
///
/// The offer `e` tag is marked `root`, so an observer holding only public tags can join the claim
/// to its offer without guessing at `e`-tag position.
///
/// `agents` advertises the harnesses this seller can run (preference order) as `["agents", …]`
/// (§6.2), so the buyer's award filter can hold the claim to the harness its job asked for.
/// Empty ⇒ the tag is omitted rather than sent empty.
///
/// `capability` adds the #784 FILTERABLE fields. They are here and not only on the kind-30340 beat
/// because the buyer's award filter reads the CLAIM — the claim is contemporaneous with the offer
/// and needs no relay read inside the award decision, whereas the beat is periodic. The display-only
/// fields are deliberately NOT carried: nothing in the award decision reads them, so they would be
/// weight on every claim with no reader.
///
/// Both this and the beat take their filterable tags from
/// [`crate::heartbeat::SeatCapability::filterable_tags`] — one function, so the two events cannot
/// spell a shared field differently.
pub fn claim_draft(
    offer_id: &str,
    buyer_pubkey: &str,
    seller_pubkey: &str,
    payment: ClaimPayment<'_>,
    agents: &[String],
    capability: &crate::heartbeat::SeatCapability,
) -> EventDraft {
    let mut tags = vec![
        TagSpec::new(["e", offer_id, "", "root"]),
        TagSpec::new(["p", buyer_pubkey]),
        TagSpec::new(["p", seller_pubkey]),
    ];
    // §2.2 — EXACTLY ONE of the two statements, never both and never neither. `ClaimPayment` is what
    // makes that structural: there is no way to hand this function a free claim with a `creq`, or a
    // priced claim without one, so the shape the buyer's award filter refuses cannot be built here.
    match payment {
        ClaimPayment::Sat(creq) => tags.push(TagSpec::new(["creq", creq])),
        ClaimPayment::None => tags.push(TagSpec::new([PAYMENT_TAG, PAYMENT_NONE])),
    }
    if let Some(tag) = crate::heartbeat::agent_tag(agents) {
        tags.push(tag);
    }
    tags.extend(capability.filterable_tags());
    status_draft(JOB_CLAIM_KIND, "processing", tags)
}

/// Kind-award AWARD draft (`status=accepted`). Buyer-authored selection of a claim — e-tags the
/// offer (root) + the winning claim, p-tags the buyer and the awarded seller. The seller runs its
/// agent only once this award names its own claim, so a job drawing many claims burns compute on
/// one seller. Its own buyer-authored kind — a selection must not ride the seller's feedback kind.
pub fn award_draft(
    offer_id: &str,
    claim_id: &str,
    buyer_pubkey: &str,
    seller_pubkey: &str,
) -> EventDraft {
    status_draft(
        JOB_AWARD_KIND,
        "accepted",
        vec![
            TagSpec::new(["e", offer_id, "", "root"]),
            TagSpec::new(["e", claim_id]),
            TagSpec::new(["p", buyer_pubkey]),
            TagSpec::new(["p", seller_pubkey]),
        ],
    )
}

/// Kind-accept ACCEPT draft (`status=accepted`). Buyer-authored pay-bind against one verified
/// result — same tag shape as [`award_draft`], on its own kind.
///
/// The kind is the whole point. Selection and pay-authorisation are different statements about a
/// job, and while they shared `JOB_AWARD_KIND` the only way to tell them apart was to count events
/// for that job — which is not a discriminator, because two events of one kind is also what a
/// re-publish looks like. A seller could not distinguish claim-won from pay-authorised, and any
/// award-presence read had to reconcile a multiplicity it could not interpret.
pub fn accept_draft(
    offer_id: &str,
    claim_id: &str,
    buyer_pubkey: &str,
    seller_pubkey: &str,
) -> EventDraft {
    status_draft(
        JOB_ACCEPT_KIND,
        "accepted",
        vec![
            TagSpec::new(["e", offer_id, "", "root"]),
            TagSpec::new(["e", claim_id]),
            TagSpec::new(["p", buyer_pubkey]),
            TagSpec::new(["p", seller_pubkey]),
        ],
    )
}

/// The two ids a buyer-authored selection or pay-bind carries: the offer it roots on and the claim
/// it names. Both are read from the event's `e` tags — the `root`-marked `e` is the offer, the other
/// `e` the claim. A seller matches `claim_id` against its own published claim to decide
/// execute-versus-release.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedAward {
    pub offer_id: String,
    pub claim_id: String,
}

/// Parse a kind-award AWARD event into the offer + winning-claim ids it selects, or `None` when the
/// event is not an award or lacks the two `e` tags. Pure over the draft so the seller's match logic
/// is unit-testable.
pub fn parse_award(event: &EventDraft) -> Option<ParsedAward> {
    if event.kind != JOB_AWARD_KIND {
        return None;
    }
    parse_offer_and_claim_tags(event)
}

/// Parse a kind-accept ACCEPT event into the offer + claim ids its pay-bind names, or `None` when
/// the event is not an accept or lacks the two `e` tags.
///
/// Deliberately a separate entry point rather than a widened [`parse_award`]: a caller that means
/// "is this a selection?" and a caller that means "is this a pay-bind?" must not be able to satisfy
/// each other by accident, which is the failure the shared kind produced.
pub fn parse_accept(event: &EventDraft) -> Option<ParsedAward> {
    if event.kind != JOB_ACCEPT_KIND {
        return None;
    }
    parse_offer_and_claim_tags(event)
}

/// The offer + claim `e`-tag shape shared by AWARD and ACCEPT. Written once: the two events carry
/// identical tags and differ only by kind, so duplicating this would be one fact in two places.
/// Each public parser gates on its own kind before calling in.
fn parse_offer_and_claim_tags(event: &EventDraft) -> Option<ParsedAward> {
    let e_tags: Vec<&TagSpec> = event
        .tags
        .iter()
        .filter(|tag| tag.first() == Some("e"))
        .collect();
    let is_root = |tag: &TagSpec| tag.0.get(3).map(String::as_str) == Some("root");
    let offer_id = e_tags
        .iter()
        .find(|tag| is_root(tag))
        .and_then(|tag| tag.value())?;
    let claim_id = e_tags
        .iter()
        .find(|tag| !is_root(tag))
        .and_then(|tag| tag.value())?;
    Some(ParsedAward {
        offer_id: offer_id.to_owned(),
        claim_id: claim_id.to_owned(),
    })
}

/// The settled offer id a co-signed kind-3400 receipt names, or `None` when the event is not a
/// receipt or carries no `root`-marked `e` tag. A receipt roots its offer exactly as every other
/// lifecycle stage does (`["e", offer_id, "", "root"]`, see [`receipt_draft`]); the other `e` is the
/// result, not a claim, so only the root id is returned. Pure over the draft so the seller's
/// terminal-eligibility gate is unit-testable, and gated on the kind so a caller that means "which
/// offer did this receipt settle?" can never be satisfied by a non-receipt event.
pub fn settled_offer_id(event: &EventDraft) -> Option<String> {
    if event.kind != JOB_RECEIPT_KIND {
        return None;
    }
    event
        .tags
        .iter()
        .filter(|tag| tag.first() == Some("e"))
        .find(|tag| tag.0.get(3).map(String::as_str) == Some("root"))
        .and_then(|tag| tag.value())
        .map(str::to_owned)
}

/// Optional git delivery tags on a result-kind result (`delivery=git` + repo/branch/commit).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitResultTags<'a> {
    pub repo: &'a str,
    pub branch: &'a str,
    pub commit_sha: &'a str,
}

/// Kind-result draft. Pass `Some(git)` to attach delivery/repo/branch/commit tags;
/// `exec_metadata` appends the seller-claimed usage block (may be empty).
pub fn result_draft(
    offer_id: &str,
    buyer_pubkey: &str,
    output: &str,
    amount_sats: u64,
    job_hash: &str,
    seller_signature: &str,
    content: impl Into<String>,
    git: Option<GitResultTags<'_>>,
    exec_metadata: &[TagSpec],
) -> EventDraft {
    let mut tags = vec![
        TagSpec::new(["e", offer_id, "", "root"]),
        TagSpec::new(["p", buyer_pubkey]),
    ];
    if let Some(git) = git {
        tags.push(TagSpec::new(["delivery", "git"]));
        tags.push(TagSpec::new(["output", output]));
        tags.push(TagSpec::new(["commit", git.commit_sha]));
        tags.push(TagSpec::new(["repo", git.repo]));
        tags.push(TagSpec::new(["branch", git.branch]));
    } else {
        tags.push(TagSpec::new(["output", output]));
    }
    tags.push(TagSpec::new(["amount", &amount_sats.to_string(), "sat"]));
    tags.push(TagSpec::new(["job-hash", job_hash]));
    tags.push(TagSpec::new(["sig", "seller", seller_signature]));
    // exec-metadata (seller-claimed, unsigned — sig/seller does NOT cover it).
    tags.extend(exec_metadata.iter().cloned());
    tags.push(maxplayer_tag());
    tags.push(version_tag());
    EventDraft::new(JOB_RESULT_KIND, tags, content)
}

/// Thin wrapper: result-kind git delivery via [`result_draft`] + [`GitResultTags`].
/// `exec_metadata` is the optional seller-claimed usage block (may be empty).
///
/// `output` MUST echo the offer's `["output", …]` tag. A v2 buyer binds the result's `output` to
/// the offer's and drops a mismatching result as not-a-delivery (#1065: a fixed `text/plain` here
/// made every `application/json` git job undeliverable, so honest sellers went unpaid).
pub fn git_result_draft(
    offer_id: &str,
    buyer_pubkey: &str,
    output: &str,
    repo: &str,
    branch: &str,
    commit_sha: &str,
    amount_sats: u64,
    job_hash: &str,
    seller_signature: &str,
    content: impl Into<String>,
    exec_metadata: &[TagSpec],
) -> EventDraft {
    result_draft(
        offer_id,
        buyer_pubkey,
        output,
        amount_sats,
        job_hash,
        seller_signature,
        content,
        Some(GitResultTags {
            repo,
            branch,
            commit_sha,
        }),
        exec_metadata,
    )
}

/// True when the OFFER declares that this buyer can read `mode` deliveries.
///
/// FAIL-CLOSED: an offer with no `["param","accepts-delivery",…]` tag accepts git only, so this
/// returns `false` for every other mode. A seller MUST gate an inline delivery on this.
pub fn offer_accepts_delivery_mode(tags: &[TagSpec], mode: &str) -> bool {
    if mode == DELIVERY_MODE_GIT {
        return true;
    }
    param_values(tags, ACCEPTS_DELIVERY_PARAM)
        .iter()
        .any(|declared| declared == mode)
}

/// Kind-result draft for an INLINE delivery: the answer travels in the event's own content and
/// there is no git object anywhere, so no `repo`/`branch`/`commit` tag is emitted.
///
/// §6.4 requires those three only alongside `["delivery","git"]`, so this shape is valid v1. The
/// binding a git delivery gets from the commit oid is carried here by the co-signed preimage
/// instead: [`crate::receipt::DeliveryKind::Inline`] over
/// [`crate::receipt::result_content_hash_hex`] of this same content.
pub fn inline_result_draft(
    offer_id: &str,
    buyer_pubkey: &str,
    output: &str,
    amount_sats: u64,
    job_hash: &str,
    seller_signature: &str,
    answer: impl Into<String>,
    exec_metadata: &[TagSpec],
) -> EventDraft {
    let mut tags = vec![
        TagSpec::new(["e", offer_id, "", "root"]),
        TagSpec::new(["p", buyer_pubkey]),
        TagSpec::new(["delivery", DELIVERY_MODE_INLINE]),
        TagSpec::new(["output", output]),
        TagSpec::new(["amount", &amount_sats.to_string(), "sat"]),
        TagSpec::new(["job-hash", job_hash]),
        TagSpec::new(["sig", "seller", seller_signature]),
    ];
    // exec-metadata (seller-claimed, unsigned — sig/seller does NOT cover it), same as the git shape.
    tags.extend(exec_metadata.iter().cloned());
    tags.push(maxplayer_tag());
    tags.push(version_tag());
    EventDraft::new(JOB_RESULT_KIND, tags, answer)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InlineResultParseError {
    WrongKind(u16),
    MissingTag(&'static str),
    /// Namespace guard: a result event without the `["t","maxplayer"]` tag.
    MissingMaxplayerTag,
    UnsupportedDelivery(String),
    /// `delivery=inline` arriving with a git locator tag. The two shapes are exclusive: a reader
    /// that tolerated both could be steered to verify one and materialize the other.
    GitTagOnInline(&'static str),
    /// An inline delivery whose content is empty. This is the inline analogue of the empty tree —
    /// the node refuses it before publish, and the buyer refuses it again here.
    EmptyContent,
}

impl fmt::Display for InlineResultParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WrongKind(kind) => write!(f, "expected kind {JOB_RESULT_KIND}, got {kind}"),
            Self::MissingTag(tag) => write!(f, "missing required inline result tag {tag}"),
            Self::MissingMaxplayerTag => write!(f, "missing t=maxplayer tag"),
            Self::UnsupportedDelivery(delivery) => {
                write!(f, "unsupported result delivery {delivery:?}")
            }
            Self::GitTagOnInline(tag) => {
                write!(f, "inline delivery carries git tag {tag}")
            }
            Self::EmptyContent => write!(f, "inline delivery carries no answer"),
        }
    }
}

impl std::error::Error for InlineResultParseError {}

/// Parses the buyer-visible answer carried by an INLINE result event.
///
/// Returns the answer exactly as delivered. The caller still verifies the co-signature over
/// [`crate::receipt::result_content_hash_hex`] of it — this function proves the SHAPE, never the
/// binding.
pub fn parse_inline_result_delivery(
    event: &EventDraft,
) -> Result<String, InlineResultParseError> {
    if event.kind != JOB_RESULT_KIND {
        return Err(InlineResultParseError::WrongKind(event.kind));
    }
    if !has_tag_value(&event.tags, "t", MAXPLAYER_TAG) {
        return Err(InlineResultParseError::MissingMaxplayerTag);
    }
    let delivery = first_tag_value(&event.tags, "delivery")
        .ok_or(InlineResultParseError::MissingTag("delivery"))?;
    if delivery != DELIVERY_MODE_INLINE {
        return Err(InlineResultParseError::UnsupportedDelivery(
            delivery.to_owned(),
        ));
    }
    for git_tag in ["repo", "branch", "commit"] {
        if first_tag_value(&event.tags, git_tag).is_some() {
            let named = match git_tag {
                "repo" => "repo",
                "branch" => "branch",
                _ => "commit",
            };
            return Err(InlineResultParseError::GitTagOnInline(named));
        }
    }
    if first_tag_value(&event.tags, "job-hash").is_none() {
        return Err(InlineResultParseError::MissingTag("job-hash"));
    }
    if event.content.trim().is_empty() {
        return Err(InlineResultParseError::EmptyContent);
    }
    Ok(event.content.clone())
}

/// The protocol-v1 §10 feedback reason-code vocabulary. A `FEEDBACK` carries the code as an
/// authoritative `["reason_code", <code>]` tag; `content` stays human-readable and is explanatory
/// only. A reader MUST treat the tag as authoritative for the class and MUST NOT parse `content` to
/// determine it; an unrecognised code falls back to the coarse class named by `status` (the code is a
/// newer peer, not a broken one), so the vocabulary is extensible.
///
/// The set is deliberately COMPLETE, not just the code that prompted its introduction (`no_sentinel`):
/// per §10, a vocabulary added only at the site that happened to prompt it reproduces the original
/// class-ambiguity defect with a tag sitting on top of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReasonCode {
    /// Offer amount is below the seller's rate floor — a price decline, not a work error.
    BelowRate,
    /// Offer speaks a protocol major this seat does not — a version reject, distinct from malformed.
    UnsupportedVersion,
    /// The trade's mint set does not intersect the seat's accepted mints.
    MintIncompatible,
    /// The seat is at capacity and declines to take the work.
    AtCapacity,
    /// The seat lacks a tool or capability the job requires — **it never attempted the work.**
    ///
    /// Distinct from [`Self::ExecutionFailed`] on purpose, and the distinction is the whole point:
    /// `execution_failed` reads as *tried and broke*, which attributes a fault to the run. A seat
    /// with no git handed a job that needs a clone did not break — it was never able to start. The
    /// two imply opposite operator actions (retry or fix the run, versus route to a seat that has
    /// the tool), so one label for both is the class ambiguity this vocabulary exists to remove.
    ///
    /// ⛔ **Diagnostic only. This is NOT a payment guard and must never become one.** It does not
    /// enter the award predicate and it gates no spend (#821). A seat that declines honestly is the
    /// case this labels; a seat that delivers unusable work through the RESULT path is a different
    /// problem, and a more precise word for declining does nothing against it.
    CapabilityMissing,
    /// The work execution failed (the agent could not produce the deliverable).
    ExecutionFailed,
    /// Execution succeeded but the delivery (snapshot/push/publish) failed.
    DeliveryFailed,
    /// The delivery carried no execution sentinel — a refusal that DOES count against the seller (§19).
    NoSentinel,
    /// Session jobs (docs/specs/session-jobs.md §2.3): the parked session behind a follow-up is
    /// gone. Nothing was delivered or charged, and it does not count against the seller.
    SessionExpired,
    /// Session jobs: the follow-up cannot be reviewed even without earlier history, because the
    /// minimal private review request does not fit one NIP-44 seal (#1349). Nothing ran or was
    /// charged, the session stays parked, and it does not count against the seller.
    TurnTooLarge,
}

impl ReasonCode {
    /// The stable `reason_code` tag value.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::BelowRate => "below_rate",
            Self::UnsupportedVersion => "unsupported_version",
            Self::MintIncompatible => "mint_incompatible",
            Self::AtCapacity => "at_capacity",
            Self::CapabilityMissing => "capability_missing",
            Self::ExecutionFailed => "execution_failed",
            Self::DeliveryFailed => "delivery_failed",
            Self::NoSentinel => "no_sentinel",
            Self::SessionExpired => "session_expired",
            Self::TurnTooLarge => "turn_too_large",
        }
    }
}

/// Kind-feedback FEEDBACK draft carrying the §10 `reason_code` tag — the authoritative class
/// discriminator a reader keys on. The `status` tag stays `error` (as every emitting site here
/// always has): the coarse status is a fallback for readers that do not know a code, and the buyer's
/// claim-list view keys on it, so re-classing it (a `below_rate`/`no_sentinel` refusal is `refusal`
/// per §10's table) is a deliberate view change left as a follow-up, not smuggled in here.
///
/// The offer `e` tag is marked `root`, so a failure is attributable to its job from public tags
/// alone — a refusal that cannot be joined to an offer is invisible in a seller's reliability
/// record, which is the half of reputation that only failures carry.
///
/// `content` carries the human-readable reason (a display-only mirror of the code); empty preserves the
/// historical empty-content callers.
pub fn error_draft(
    offer_id: &str,
    buyer_pubkey: &str,
    seller_pubkey: &str,
    reason_code: ReasonCode,
    content: impl Into<String>,
) -> EventDraft {
    let mut draft = status_draft(
        JOB_FEEDBACK_KIND,
        "error",
        vec![
            TagSpec::new(["e", offer_id, "", "root"]),
            TagSpec::new(["p", buyer_pubkey]),
            TagSpec::new(["p", seller_pubkey]),
            TagSpec::new(["reason_code", reason_code.as_str()]),
        ],
    );
    draft.content = content.into();
    draft
}

/// Buyer-authored rejection of one specific result/commit after deterministic verification.
pub fn reject_draft(
    offer_id: &str,
    result_id: &str,
    seller_pubkey: &str,
    rejected_commit_oid: &str,
    reason_code: crate::checks::RejectReasonCode,
    content: impl AsRef<str>,
) -> EventDraft {
    let mut draft = status_draft(
        JOB_REJECT_KIND,
        "rejected",
        vec![
            TagSpec::new(["e", offer_id, "", "root"]),
            TagSpec::new(["e", result_id, "", "reply"]),
            TagSpec::new(["p", seller_pubkey]),
            TagSpec::new(["commit", rejected_commit_oid]),
            TagSpec::new(["reason_code", reason_code.as_str()]),
        ],
    );
    draft.content = log_safe_text(content.as_ref());
    draft
}

/// Delivery binding echoed into a kind-3400 receipt. Both fields are in the
/// co-signed preimage, so the settled receipt attests which git object was paid for and
/// its kind (commit vs tree) is not forgeable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReceiptDelivery<'a> {
    /// Full lowercase git oid of the delivered object.
    pub integrity_hash: &'a str,
    /// `fork` | `patch`.
    pub kind: &'a str,
}

/// SHA-256 hex of a seller-authored NUT-18 payment request string.
///
/// The bind is over the FULL `creq` tag-value string (the `creqA…` base64url-CBOR string) as
/// UTF-8 bytes — never a re-decoded/re-encoded form — so buyer and seller hash byte-identical
/// input. Both the attempt id ([`crate::payment::PaymentKey`]) and the co-signed receipt preimage
/// ([`crate::receipt::ReceiptPreimage`]) bind this hash, and the receipt event carries it as a
/// `["creq-hash", <hex>]` tag.
pub fn creq_hash_hex(creq: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(creq.as_bytes());
    hex::encode(hasher.finalize())
}

/// Buyer-authored kind-3400 receipt draft. Fixed tag order + a pinned `created_at` at the
/// event-build site give a deterministic event id (idempotent republish). `delivery` adds
/// the delivery binding tags; `exec_metadata` appends the buyer's filtered echo (may be empty —
/// seller-claimed, NOT covered by the co-signatures). `creq_hash` is the seller-authored
/// request hash bound into the co-signed preimage; `None` for a claim that carries no `creq`.
pub fn receipt_draft(
    offer_id: &str,
    result_id: &str,
    buyer_pubkey: &str,
    seller_pubkey: &str,
    mint: &str,
    amount_sats: u64,
    job_hash: &str,
    seller_signature: &str,
    buyer_signature: &str,
    creq_hash: Option<&str>,
    delivery: Option<ReceiptDelivery<'_>>,
    exec_metadata: &[TagSpec],
) -> EventDraft {
    let mut tags = vec![
        TagSpec::new(["job-hash", job_hash]),
        TagSpec::new(["amount", &amount_sats.to_string(), "sat"]),
        TagSpec::new(["e", offer_id, "", "root"]),
        TagSpec::new(["e", result_id, "", "reply"]),
        TagSpec::new(["p", buyer_pubkey]),
        TagSpec::new(["p", seller_pubkey]),
        TagSpec::new(["mint", mint]),
        TagSpec::new(["sig", "seller", seller_signature]),
        TagSpec::new(["sig", "buyer", buyer_signature]),
    ];
    // Emit the seller-authored request hash alongside the mint/job-hash tags when the trade
    // bound one. A trade with no creq omits the tag entirely.
    if let Some(creq_hash) = creq_hash {
        tags.push(TagSpec::new(["creq-hash", creq_hash]));
    }
    if let Some(delivery) = delivery {
        tags.push(TagSpec::new([
            "delivery_integrity_hash",
            delivery.integrity_hash,
        ]));
        tags.push(TagSpec::new(["delivery_kind", delivery.kind]));
    }
    tags.extend(exec_metadata.iter().cloned());
    tags.push(maxplayer_tag());
    tags.push(version_tag());
    EventDraft::new(JOB_RECEIPT_KIND, tags, "")
}

/// Build a `status`-tagged draft of the given kind (claim `claim`, award `award`, feedback `feedback`).
/// Claim, award, and feedback are distinct kinds; the `status` tag is retained so status-based
/// view logic can read a single field across them.
fn status_draft(kind: u16, status: &str, mut tags: Vec<TagSpec>) -> EventDraft {
    tags.insert(0, TagSpec::new(["status", status]));
    tags.push(maxplayer_tag());
    tags.push(version_tag());
    EventDraft::new(kind, tags, "")
}

fn first_tag<'a>(tags: &'a [TagSpec], name: &str) -> Option<&'a TagSpec> {
    tags.iter()
        .find(|tag| tag.0.first().map(String::as_str) == Some(name))
}

fn first_tag_value<'a>(tags: &'a [TagSpec], name: &str) -> Option<&'a str> {
    first_tag(tags, name).and_then(TagSpec::value)
}

fn has_tag_value(tags: &[TagSpec], name: &str, value: &str) -> bool {
    tags.iter().any(|tag| {
        tag.0.first().map(String::as_str) == Some(name)
            && tag.0.get(1).map(String::as_str) == Some(value)
    })
}

fn maxplayer_tag() -> TagSpec {
    TagSpec::new(["t", MAXPLAYER_TAG])
}

fn version_tag() -> TagSpec {
    TagSpec::new(["v", PROTOCOL_VERSION])
}

#[cfg(feature = "gateway")]
pub mod nostr {
    use nostr_sdk::prelude::{EventBuilder, Kind, Tag};

    use super::{EventDraft, TagSpec};

    pub fn event_builder(
        draft: &EventDraft,
    ) -> Result<EventBuilder, nostr_sdk::prelude::tag::Error> {
        let mut builder = EventBuilder::new(Kind::Custom(draft.kind), draft.content.clone());
        builder.allow_self_tagging = true;
        for tag in &draft.tags {
            builder = builder.tag(to_tag(tag)?);
        }
        Ok(builder)
    }

    fn to_tag(tag: &TagSpec) -> Result<Tag, nostr_sdk::prelude::tag::Error> {
        Tag::parse(tag.0.clone())
    }
}

/// The seller-authored NUT-18 payment request (`creq…`).
///
/// The party getting paid authors the payment terms: at claim time the seller builds a
/// NUT-18 [`PaymentRequest`] (amount `a`, unit `u`, accepted mints `m`, a nostr transport
/// to its own key, single-use `s`, no `nut10` locking condition) using the cashu crate's
/// shipped `nut18` types, and attaches its `creqA…` `Display` as the claim's `["creq", …]`
/// tag (see [`claim_draft`]). Buyers read it back with [`parse_creq`]. The encoding is never
/// hand-rolled — CBOR/base64 and the `creqA` prefix come from cashu's `PaymentRequest`.
#[cfg(feature = "wallet")]
pub mod creq {
    use std::fmt;
    use std::str::FromStr;

    use cashu::nuts::nut18::{PaymentRequest, PaymentRequestBuilder, Transport, TransportType};
    use cashu::{CurrencyUnit, MintUrl};
    use nostr_sdk::prelude::{Nip19Profile, ToBech32};
    use nostr_sdk::PublicKey;

    /// Failure building or parsing a claim `creq`.
    #[derive(Debug)]
    pub enum CreqError {
        /// An `accepted_mints` entry is not a well-formed mint URL.
        Mint(String),
        /// The seller pubkey is not valid hex / not a valid key.
        SellerKey(String),
        /// Encoding the seller nprofile failed.
        Nprofile(String),
        /// Building the NUT-18 transport failed (missing required field).
        Transport(&'static str),
        /// The `creq` string did not parse as a NUT-18 payment request.
        Parse(String),
    }

    impl fmt::Display for CreqError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                Self::Mint(m) => write!(f, "creq: invalid accepted mint url: {m}"),
                Self::SellerKey(e) => write!(f, "creq: invalid seller pubkey: {e}"),
                Self::Nprofile(e) => write!(f, "creq: nprofile encode failed: {e}"),
                Self::Transport(e) => write!(f, "creq: transport build failed: {e}"),
                Self::Parse(e) => write!(f, "creq: parse failed: {e}"),
            }
        }
    }

    impl std::error::Error for CreqError {}

    /// Build the seller-authored NUT-18 payment request for a claim and return its `creqA…`
    /// encoding for the claim's `["creq", …]` tag.
    ///
    /// - `payment_id` → NUT-18 `i` (the job/attempt id).
    /// - `amount`/`unit` → `a`/`u`, copied from the offer.
    /// - `accepted_mints` → `m`, the seller's own accepted-mint list (order preserved; the
    ///   first entry is the seller's advertised default).
    /// - `seller_pubkey_hex` → one nostr [`Transport`] whose target is the seller's `nprofile`
    ///   with a `[["n","17"]]` NIP-17 tag.
    ///
    /// `s = true` (single-use: one claim, one payment) and no `nut10` locking condition is set
    /// (payment is not coupled to a delivery/attestation condition).
    pub fn build_seller_creq(
        payment_id: &str,
        amount: u64,
        unit: &str,
        accepted_mints: &[String],
        seller_pubkey_hex: &str,
    ) -> Result<String, CreqError> {
        // CurrencyUnit::from_str is infallible (unknown units fall back to Custom), so an
        // offer unit always maps to a NUT-18 unit.
        let unit = CurrencyUnit::from_str(unit).unwrap_or(CurrencyUnit::Custom(unit.to_owned()));
        let mut mints = accepted_mints
            .iter()
            .map(|m| {
                let mint = MintUrl::from_str(m)
                    .map_err(|e| CreqError::Mint(format!("{m}: {e}")))?;
                // Validate URL structure without using Url's port-stripped spelling.
                nostr_sdk::Url::parse(m).map_err(|e| CreqError::Mint(format!("{m}: {e}")))?;
                Ok::<_, CreqError>(mint)
            })
            .collect::<Result<Vec<_>, _>>()?;
        // Keep seller preference order, but never emit normalized-equal invoice mints.
        let mut seen = std::collections::BTreeSet::new();
        mints.retain(|mint| seen.insert(mint.to_string()));
        let seller_key = PublicKey::from_hex(seller_pubkey_hex)
            .map_err(|e| CreqError::SellerKey(e.to_string()))?;
        // Empty relay list: the transport addresses the seller's key; relay hints are optional.
        let nprofile = Nip19Profile::new(seller_key, [])
            .to_bech32()
            .map_err(|e| CreqError::Nprofile(e.to_string()))?;
        let transport = Transport::builder()
            .transport_type(TransportType::Nostr)
            .target(nprofile)
            .add_tag(vec!["n".to_string(), "17".to_string()])
            .build()
            .map_err(CreqError::Transport)?;
        let request = PaymentRequestBuilder::default()
            .payment_id(payment_id)
            .amount(amount)
            .unit(unit)
            .single_use(true)
            .mints(mints)
            .add_transport(transport)
            .build();
        Ok(request.to_string())
    }

    /// Parse a claim's `creq` tag value back into a NUT-18 [`PaymentRequest`]. Accepts the
    /// `creqA…` (CBOR) form emitted by [`build_seller_creq`]; `PaymentRequest::from_str` also
    /// accepts the NUT-26 `creqB…` bech32 form.
    pub fn parse_creq(tag_value: &str) -> Result<PaymentRequest, CreqError> {
        PaymentRequest::from_str(tag_value).map_err(|e| CreqError::Parse(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn reject_draft_carries_root_reply_commit_reason_and_safe_content() {
        let oid = "a".repeat(40);
        let draft = reject_draft("offer", "result", "seller", &oid,
            crate::checks::RejectReasonCode::VerifyReservedPath,
            format!("why\n{}", "x".repeat(100)));
        assert_eq!(draft.kind, JOB_REJECT_KIND, "rejection uses kind 3407");
        assert!(draft.tags.iter().any(|t| t.0 == ["e", "offer", "", "root"]), "root tag binds the offer");
        assert!(draft.tags.iter().any(|t| t.0 == ["e", "result", "", "reply"]), "reply tag binds the rejected result");
        assert!(draft.tags.iter().any(|t| t.first() == Some("commit") && t.value() == Some(oid.as_str())), "commit tag binds the refused oid");
        assert!(draft.tags.iter().any(|t| t.0 == ["reason_code", "verify_reserved_path"]), "reason tag uses the closed enum wire code");
        assert!(draft.tags.iter().any(|t| t.0 == ["status", "rejected"]), "status is rejected");
        assert!(draft.tags.iter().any(|t| t.0 == ["t", "maxplayer"]), "namespace tag is present");
        assert!(draft.tags.iter().any(|t| t.0 == ["v", "1"]), "version tag is present");
        assert!(!draft.content.contains('\n'), "human reason strips control characters");
        assert_eq!(draft.content.chars().count(), LOG_SAFE_TEXT_CAP, "human reason uses the shared log-safe cap");
    }

    // TOOTH — an offer's harness request rides the existing `param` grammar and round-trips, and
    // "no preference" has exactly ONE representation on the wire: no tag. `any` and blank
    // canonicalise to that same absence, so a buyer stating indifference and one omitting it post
    // byte-identical offers.
    #[test]
    fn offer_carries_a_requested_agent_or_nothing_at_all() {
        let plain = OfferDraft::untargeted("t", "text/plain", 5, 1_800_000_001);
        let asking = plain.clone().requesting_agent(Some("Codex"));
        let draft = asking.to_event_draft();
        let param = draft
            .tags
            .iter()
            .find(|tag| tag.first() == Some("param") && tag.0.get(1).map(String::as_str) == Some("agent"))
            .expect("offer carries the agent param");
        assert_eq!(param.0, vec!["param", "agent", "codex"], "canonicalised on the way out");
        assert_eq!(
            parse_offer(&draft).expect("parse").requested_agent.as_deref(),
            Some("codex")
        );

        for indifferent in [None, Some("any"), Some("  "), Some("ANY")] {
            let draft = plain.clone().requesting_agent(indifferent).to_event_draft();
            assert_eq!(
                draft,
                plain.to_event_draft(),
                "{indifferent:?} must post the same offer as no request at all"
            );
            assert_eq!(parse_offer(&draft).expect("parse").requested_agent, None);
        }
    }

    // #897 — the capability request survives the wire: draft → tags → parse, both axes.
    //
    // A request is only worth anything if the value the AWARD FILTER reads equals the value the
    // buyer posted, so this asserts the parsed values and not just the tag shapes: a correct tag
    // read back wrong is the same outcome as no tag at all, and the tag assertion alone cannot
    // see it.
    #[test]
    fn offer_carries_the_capability_request_across_the_wire() {
        let asking = OfferDraft::untargeted("t", "text/plain", 5, 1_800_000_001)
            .requiring_capability(
                Some("codex"),
                Some("gpt-5.6-sol[low]"),
                &["rust".to_owned(), "node".to_owned()],
            );
        let draft = asking.to_event_draft();

        let family = draft
            .tags
            .iter()
            .find(|tag| tag.first() == Some("param") && tag.0.get(1).map(String::as_str) == Some("harness_family"))
            .expect("offer carries the harness family param");
        assert_eq!(family.0, vec!["param", "harness_family", "codex"]);

        // The model value is whatever the harness reported, verbatim — bracket and dot included. A
        // request is matched against the advertisement by exact equality, so any normalisation here
        // would silently stop matching the seats that advertise these ids.
        let model = draft
            .tags
            .iter()
            .find(|tag| tag.first() == Some("param") && tag.0.get(1).map(String::as_str) == Some("harness_model"))
            .expect("offer carries the harness model param");
        assert_eq!(model.0, vec!["param", "harness_model", "gpt-5.6-sol[low]"]);

        // ONE multi-value tag, not one tag per token: the readers take the first matching tag, so a
        // second would be silently dropped and the buyer filtered on a subset of its own request.
        let capability: Vec<_> = draft
            .tags
            .iter()
            .filter(|tag| tag.first() == Some("param") && tag.0.get(1).map(String::as_str) == Some("capability"))
            .collect();
        assert_eq!(capability.len(), 1, "the capability request is ONE multi-value tag");
        assert_eq!(capability[0].0, vec!["param", "capability", "rust", "node"]);

        let parsed = parse_offer(&draft).expect("parse");
        assert_eq!(parsed.requested_harness_family.as_deref(), Some("codex"));
        assert_eq!(parsed.requested_model.as_deref(), Some("gpt-5.6-sol[low]"));
        assert_eq!(parsed.required_capabilities, vec!["rust", "node"]);
    }

    // #897 — a job that asks for nothing posts the offer it always did, BYTE-IDENTICAL.
    //
    // Filtering is opt-in per offer, and this is what makes it opt-in on the WIRE rather than only
    // inside the predicate. The empty and whitespace forms are covered together because they must
    // reach the same place: "no requirement" has exactly one representation, so a padded value
    // cannot become a request no seat can ever match.
    #[test]
    fn an_absent_capability_request_posts_a_byte_identical_offer() {
        let plain = OfferDraft::untargeted("t", "text/plain", 5, 1_800_000_001);
        for (family, model, capabilities) in [
            (None, None, Vec::new()),
            (Some(""), Some(""), Vec::new()),
            (Some("   "), Some("\t"), vec!["".to_owned(), "  ".to_owned()]),
        ] {
            let asking = plain.clone().requiring_capability(family, model, &capabilities);
            assert_eq!(
                asking.to_event_draft(),
                plain.to_event_draft(),
                "{family:?}/{model:?}/{capabilities:?} must post the same offer as no request at all"
            );
            let parsed = parse_offer(&asking.to_event_draft()).expect("parse");
            assert_eq!(parsed.requested_harness_family, None);
            assert_eq!(parsed.requested_model, None);
            assert!(parsed.required_capabilities.is_empty());
        }
    }

    // #897 — readers normalize what SOMEONE ELSE wrote. Our own emitters already trim, so this is
    // the only case that matters: a padded value read raw becomes a request no operator typed and
    // no seat can match, and for the filterable fields it decides awards.
    #[test]
    fn the_capability_request_reader_normalizes_a_hand_written_offer() {
        let mut draft = OfferDraft::untargeted("t", "text/plain", 5, 1_800_000_001).to_event_draft();
        draft.tags.push(TagSpec::new(["param", "harness_family", "  codex  "]));
        draft.tags.push(TagSpec(vec![
            "param".to_owned(),
            "capability".to_owned(),
            " rust ".to_owned(),
            "   ".to_owned(),
            "rust".to_owned(),
            "node".to_owned(),
        ]));

        let parsed = parse_offer(&draft).expect("parse");
        assert_eq!(
            parsed.requested_harness_family.as_deref(),
            Some("codex"),
            "a padded family must equal the family a seat advertises"
        );
        assert_eq!(
            parsed.required_capabilities,
            vec!["rust", "node"],
            "blank values state nothing and a repeated token is one requirement"
        );
    }

    // TOOTH — a claim advertises the harnesses its seller can run, in order; a seller that states
    // none emits a byte-identical pre-registry claim rather than an empty tag.
    #[test]
    fn claim_advertises_its_harnesses_in_order() {
        let advertised = claim_draft(
            "job-1",
            "buyer",
            "seller",
            crate::gateway::ClaimPayment::Sat("creqAtest"),
            &["claude".to_owned(), "codex".to_owned()],
            &Default::default(),
        );
        let tag = advertised
            .tags
            .iter()
            .find(|tag| tag.first() == Some("agents"))
            .expect("claim advertises its harnesses");
        assert_eq!(tag.0, vec!["agents", "claude", "codex"]);
        assert_eq!(
            crate::heartbeat::agents_from_tags(&advertised.tags),
            vec!["claude", "codex"]
        );

        let silent = claim_draft("job-1", "buyer", "seller", crate::gateway::ClaimPayment::Sat("creqAtest"), &[], &Default::default());
        assert!(silent.tags.iter().all(|tag| tag.first() != Some("agents")));
        assert!(crate::heartbeat::agents_from_tags(&silent.tags).is_empty());
    }

    use super::*;

    const BUYER: &str = "buyer";
    const SELLER: &str = "seller";
    const OTHER_SELLER: &str = "other-seller";
    const TESTNUT_MINT_URL: &str = "https://testnut.cashu.space";

    #[test]
    fn offer_draft_uses_locked_job_microstandard_tags() {
        let draft = OfferDraft::new(
            "write hello.txt",
            "text/plain",
            7,
            1_800_000_000,
            SELLER,
        )
        .to_event_draft();

        assert_eq!(draft.kind, JOB_OFFER_KIND);
        assert_eq!(draft.content, "");
        assert_eq!(
            draft.tags,
            vec![
                TagSpec::new(["i", "write hello.txt"]),
                TagSpec::new(["output", "text/plain"]),
                TagSpec::new(["amount", "7", "sat"]),
                TagSpec::new(["param", "deadline", "1800000000"]),
                TagSpec::new(["p", SELLER]),
                TagSpec::new(["t", MAXPLAYER_TAG]),
                TagSpec::new(["v", PROTOCOL_VERSION]),
            ]
        );
    }

    #[test]
    fn untargeted_offer_draft_omits_seller_tag() {
        let draft = OfferDraft::untargeted(
            "write hello.txt",
            "text/plain",
            7,
            1_800_000_000,
        )
        .to_event_draft();

        assert_eq!(draft.kind, JOB_OFFER_KIND);
        assert!(!has_tag_value(&draft.tags, "p", SELLER));
        assert_eq!(
            parse_offer(&draft).expect("parse offer").seller_pubkey,
            None
        );
    }

    #[test]
    fn parse_offer_round_trips_locked_tags() {
        let draft = OfferDraft::new(
            "summarize",
            "application/json",
            3,
            1_800_000_001,
            SELLER,
        )
        .to_event_draft();

        assert_eq!(
            parse_offer(&draft).expect("parse offer"),
            ParsedOffer {
                payment_mode: crate::gateway::PaymentMode::Sat,
                accepts_delivery: Vec::new(),
                task: "summarize".into(),
                output: "application/json".into(),
                amount: 3,
                unit: "sat".into(),
                deadline_unix: 1_800_000_001,
                seller_pubkey: Some(SELLER.into()),
                requested_agent: None,
                requested_harness_family: None,
                requested_model: None,
                required_capabilities: Vec::new(),
            }
        );
    }

    // Wire-cutover red-leg (rename PR B): a v1 offer round-trips, and the pre-flip wire is rejected
    // BOTH ways — t=mobee as out-of-namespace, v=0 as an unsupported version. This is the partition
    // the flag day accepts: rc.2 seats still speaking t=mobee / v=0 are invisible to a v1 parser.
    #[test]
    fn legacy_mobee_v0_offer_is_rejected_under_v1() {
        let ok = OfferDraft::new("summarize", "application/json", 3, 1_800_000_001, SELLER)
            .to_event_draft();
        assert!(parse_offer(&ok).is_ok(), "a v1 offer (t=maxplayer, v=1) must round-trip");

        let mut legacy_tag = ok.clone();
        for tag in legacy_tag.tags.iter_mut() {
            if tag.first() == Some("t") {
                tag.0 = vec!["t".to_owned(), "mobee".to_owned()];
            }
        }
        assert!(
            matches!(parse_offer(&legacy_tag), Err(OfferParseError::MissingMaxplayerTag)),
            "a legacy t=mobee offer must be rejected as outside the maxplayer namespace"
        );

        let mut legacy_ver = ok.clone();
        for tag in legacy_ver.tags.iter_mut() {
            if tag.first() == Some("v") {
                tag.0 = vec!["v".to_owned(), "0".to_owned()];
            }
        }
        assert!(
            matches!(parse_offer(&legacy_ver), Err(OfferParseError::UnsupportedVersion(v)) if v == "0"),
            "a legacy v=0 offer must be rejected as an unsupported version"
        );
    }

    #[test]
    fn targeting_helpers_fail_closed_for_targeted_offers() {
        let targeted = parse_offer(
            &OfferDraft::new("task", "text/plain", 1, 2, SELLER).to_event_draft(),
        )
        .expect("targeted offer");
        let untargeted = parse_offer(
            &OfferDraft::untargeted("task", "text/plain", 1, 2).to_event_draft(),
        )
        .expect("untargeted offer");

        assert!(is_targeted(&targeted));
        assert!(!is_targeted(&untargeted));
        assert!(targeted.seller_matches(SELLER));
        assert!(!targeted.seller_matches(OTHER_SELLER));
        assert!(untargeted.seller_matches(OTHER_SELLER));
        assert_seller_matches(&targeted, SELLER).expect("matching seller");
        assert_seller_matches(&untargeted, OTHER_SELLER).expect("untargeted seller");
        assert_eq!(
            assert_seller_matches(&targeted, OTHER_SELLER),
            Err(TargetingError {
                expected: SELLER.into(),
                actual: OTHER_SELLER.into(),
            })
        );
    }

    #[test]
    fn claim_and_award_use_split_maxplayer_kinds() {
        // The claim (processing) is its own claim kind, and the buyer-authored award
        // is the award kind — each distinct from the seller's feedback kind.
        assert_eq!(
            claim_draft("offer", BUYER, SELLER, crate::gateway::ClaimPayment::Sat("creqAtest"), &[], &Default::default()),
            EventDraft::new(
                JOB_CLAIM_KIND,
                vec![
                    TagSpec::new(["status", "processing"]),
                    TagSpec::new(["e", "offer", "", "root"]),
                    TagSpec::new(["p", BUYER]),
                    TagSpec::new(["p", SELLER]),
                    TagSpec::new(["creq", "creqAtest"]),
                    TagSpec::new(["t", MAXPLAYER_TAG]),
                    TagSpec::new(["v", PROTOCOL_VERSION]),
                ],
                ""
            )
        );

        assert_eq!(
            award_draft("offer", "claim", BUYER, SELLER),
            EventDraft::new(
                JOB_AWARD_KIND,
                vec![
                    TagSpec::new(["status", "accepted"]),
                    TagSpec::new(["e", "offer", "", "root"]),
                    TagSpec::new(["e", "claim"]),
                    TagSpec::new(["p", BUYER]),
                    TagSpec::new(["p", SELLER]),
                    TagSpec::new(["t", MAXPLAYER_TAG]),
                    TagSpec::new(["v", PROTOCOL_VERSION]),
                ],
                ""
            )
        );

        // The awarded seller reads back the offer + winning-claim ids from that same award.
        assert_eq!(
            parse_award(&award_draft("offer", "claim", BUYER, SELLER)),
            Some(ParsedAward {
                offer_id: "offer".into(),
                claim_id: "claim".into(),
            })
        );
        // A non-award event yields no selection.
        assert_eq!(
            parse_award(&claim_draft("offer", BUYER, SELLER, crate::gateway::ClaimPayment::Sat("creqAtest"), &[], &Default::default())),
            None
        );
    }

    #[test]
    fn every_lifecycle_draft_roots_its_offer_e_tag() {
        // Every lifecycle stage after the offer carries exactly one `root`-marked `e` tag naming the
        // offer, so an observer holding nothing but public tags can join any stage to its job. The
        // stage this exists for is FEEDBACK: a refusal that cannot be joined to an offer is missing
        // from the seller's reliability record, and award-without-delivery is the signal that record
        // is for.
        //
        // Written over the set rather than once per builder so the shared property is asserted in
        // one place. ⚠ It does NOT catch a builder added later — nothing here enumerates the
        // builders; the crate exposes the kinds as seven separate constants and no list to check a
        // new one against. A new lifecycle builder needs a row added by hand.
        const OFFER: &str = "offer";
        let lifecycle = [
            ("claim", claim_draft(OFFER, BUYER, SELLER, crate::gateway::ClaimPayment::Sat("creqAtest"), &[], &Default::default())),
            ("award", award_draft(OFFER, "claim", BUYER, SELLER)),
            ("accept", accept_draft(OFFER, "claim", BUYER, SELLER)),
            (
                "result",
                result_draft(
                    OFFER,
                    BUYER,
                    "text/plain",
                    7,
                    "hash",
                    "seller-sig",
                    "done",
                    None,
                    &[],
                ),
            ),
            ("feedback", error_draft(OFFER, BUYER, SELLER, ReasonCode::ExecutionFailed, "refused")),
            (
                "receipt",
                receipt_draft(
                    OFFER,
                    "result",
                    BUYER,
                    SELLER,
                    TESTNUT_MINT_URL,
                    7,
                    "hash",
                    "seller-sig",
                    "buyer-sig",
                    None,
                    None,
                    &[],
                ),
            ),
        ];

        for (stage, draft) in &lifecycle {
            let rooted: Vec<&TagSpec> = draft
                .tags
                .iter()
                .filter(|tag| {
                    tag.first() == Some("e") && tag.0.get(3).map(String::as_str) == Some("root")
                })
                .collect();
            // Exactly one, not at-least-one: a second root marker would make the job root ambiguous
            // to a reader that takes the first match, which is the failure the marker removes.
            assert_eq!(
                rooted.len(),
                1,
                "{stage}: expected exactly one root-marked e tag, found {}",
                rooted.len()
            );
            assert_eq!(
                rooted[0].value(),
                Some(OFFER),
                "{stage}: the root marker must name the offer, not another event in the chain"
            );
        }

        // The stages covered are the trade block minus the offer itself. Asserted against the kind
        // constants so a renumbering cannot leave a stage silently uncovered.
        let covered: Vec<u16> = lifecycle.iter().map(|(_, draft)| draft.kind).collect();
        assert_eq!(
            covered,
            vec![
                JOB_CLAIM_KIND,
                JOB_AWARD_KIND,
                JOB_ACCEPT_KIND,
                JOB_RESULT_KIND,
                JOB_FEEDBACK_KIND,
                JOB_RECEIPT_KIND,
            ]
        );
        assert!(
            !covered.contains(&JOB_OFFER_KIND),
            "the offer is the root; it does not tag one"
        );
    }

    #[test]
    fn result_and_receipt_keep_market_tags_outside_driver() {
        let result = result_draft(
            "offer",
            BUYER,
            "text/plain",
            7,
            "hash",
            "seller-sig",
            "done",
            None,
            &[],
        );
        assert_eq!(result.kind, JOB_RESULT_KIND);
        assert_eq!(result.content, "done");
        assert!(has_tag_value(&result.tags, "job-hash", "hash"));
        assert!(has_tag_value_at(&result.tags, "sig", 1, "seller"));
        assert!(has_tag_value_at(&result.tags, "sig", 2, "seller-sig"));

        let receipt = receipt_draft(
            "offer",
            "result",
            BUYER,
            SELLER,
            TESTNUT_MINT_URL,
            7,
            "hash",
            "seller-sig",
            "buyer-sig",
            None,
            None,
            &[],
        );
        assert_eq!(receipt.kind, JOB_RECEIPT_KIND);
        assert!(has_tag_value(&receipt.tags, "mint", TESTNUT_MINT_URL));
        // No creq bound ⇒ no creq-hash tag.
        assert!(first_tag(&receipt.tags, "creq-hash").is_none());
        assert!(has_tag_value_at(&receipt.tags, "e", 1, "result"));
        assert!(has_tag_value_at(&receipt.tags, "e", 3, "reply"));
        assert_eq!(
            receipt
                .tags
                .iter()
                .filter(|tag| tag.first() == Some("sig"))
                .count(),
            2
        );
        assert!(has_tag_value_at(&receipt.tags, "sig", 1, "seller"));
        assert!(has_tag_value_at(&receipt.tags, "sig", 1, "buyer"));
        // No delivery binding requested ⇒ the binding tags are absent from the receipt.
        assert!(first_tag(&receipt.tags, "delivery_integrity_hash").is_none());
    }

    #[test]
    fn receipt_draft_binds_delivery_and_echoes_exec_metadata() {
        let exec = vec![
            TagSpec::new(["harness", "claude-agent-acp"]),
            TagSpec::new(["metadata_trust", "seller-claimed"]),
            TagSpec::new(["wall_time", "1234", "ms"]),
        ];
        let receipt = receipt_draft(
            "offer",
            "result",
            BUYER,
            SELLER,
            TESTNUT_MINT_URL,
            7,
            "hash",
            "seller-sig",
            "buyer-sig",
            Some(&"cc".repeat(32)),
            Some(ReceiptDelivery {
                integrity_hash: &"a".repeat(40),
                kind: "fork",
            }),
            &exec,
        );
        // A bound creq surfaces as a `creq-hash` tag on the receipt event.
        assert!(has_tag_value(&receipt.tags, "creq-hash", &"cc".repeat(32)));
        // Delivery binding present and typed.
        assert!(has_tag_value(
            &receipt.tags,
            "delivery_integrity_hash",
            &"a".repeat(40)
        ));
        assert!(has_tag_value(&receipt.tags, "delivery_kind", "fork"));
        // Filtered echo carried through, with its required provenance marker.
        assert!(has_tag_value(&receipt.tags, "harness", "claude-agent-acp"));
        assert!(has_tag_value(&receipt.tags, "metadata_trust", "seller-claimed"));
        // t/v markers stay last.
        assert_eq!(receipt.tags[receipt.tags.len() - 2], maxplayer_tag());
        assert_eq!(receipt.tags[receipt.tags.len() - 1], version_tag());
    }

    #[test]
    fn settled_offer_id_reads_the_root_offer_of_a_receipt_only() {
        // A co-signed receipt names its settled offer as the `root`-marked `e` tag.
        let receipt = receipt_draft(
            "the-offer", "result", BUYER, SELLER, TESTNUT_MINT_URL, 7, "hash", "seller-sig",
            "buyer-sig", None, None, &[],
        );
        assert_eq!(settled_offer_id(&receipt).as_deref(), Some("the-offer"));
        // The kind gate is load-bearing: a result carries an identical root `e` for the SAME offer,
        // but it is not a settlement signal, so "which offer did this receipt settle?" must return
        // None for it — never conflate a delivery with a settlement.
        let result = git_result_draft(
            "the-offer", BUYER, "text/plain", "https://example.invalid/repo.git", "maxplayer/job",
            &"a".repeat(40), 7, "hash", "seller-sig", "commit", &[],
        );
        assert_eq!(settled_offer_id(&result), None);
    }

    #[test]
    fn result_draft_carries_seller_claimed_exec_metadata_after_sig() {
        let exec = vec![
            TagSpec::new(["harness", "codex-acp-ng"]),
            TagSpec::new(["metadata_trust", "seller-claimed"]),
            TagSpec::new(["tokens", "3172", "total"]),
        ];
        let result = git_result_draft(
            "offer",
            BUYER,
            "text/plain",
            "https://example.invalid/repo.git",
            "maxplayer/job",
            &"a".repeat(40),
            7,
            "hash",
            "seller-sig",
            "commit",
            &exec,
        );
        assert!(has_tag_value(&result.tags, "harness", "codex-acp-ng"));
        assert!(has_tag_value(&result.tags, "metadata_trust", "seller-claimed"));
        // exec-metadata sits after the seller signature, before the protocol markers.
        let sig_at = result
            .tags
            .iter()
            .position(|tag| tag.first() == Some("sig"))
            .unwrap();
        let harness_at = result
            .tags
            .iter()
            .position(|tag| tag.first() == Some("harness"))
            .unwrap();
        assert!(harness_at > sig_at);
    }

    #[test]
    fn git_result_parses_repo_branch_and_full_commit_oid() {
        let result = EventDraft::new(
            JOB_RESULT_KIND,
            vec![
                TagSpec::new(["delivery", "git"]),
                TagSpec::new(["repo", "https://example.invalid/repo.git"]),
                TagSpec::new(["branch", "maxplayer/job"]),
                TagSpec::new(["commit", &"a".repeat(40)]),
                TagSpec::new(["t", MAXPLAYER_TAG]),
            ],
            "",
        );

        let delivery = parse_git_result_delivery(&result).expect("parse git delivery");
        assert_eq!(delivery.repo(), "https://example.invalid/repo.git");
        assert_eq!(delivery.branch(), "maxplayer/job");
        assert_eq!(delivery.commit_oid().as_str(), "a".repeat(40));
    }

    #[test]
    fn git_result_refuses_an_abbreviated_commit_oid() {
        let result = EventDraft::new(
            JOB_RESULT_KIND,
            vec![
                TagSpec::new(["delivery", "git"]),
                TagSpec::new(["repo", "repo"]),
                TagSpec::new(["branch", "work"]),
                TagSpec::new(["commit", "abc123"]),
                TagSpec::new(["t", MAXPLAYER_TAG]),
            ],
            "",
        );

        assert_eq!(
            parse_git_result_delivery(&result),
            Err(GitResultParseError::InvalidDelivery(
                DeliveryError::InvalidCommitOid
            ))
        );
    }

    #[test]
    fn git_result_cannot_redirect_away_from_the_offered_repo_or_branch() {
        let offer = EventDraft::new(
            JOB_OFFER_KIND,
            vec![
                TagSpec::new(["delivery", "git"]),
                TagSpec::new(["repo", "https://example.invalid/offered.git"]),
                TagSpec::new(["branch", "maxplayer/job"]),
            ],
            "",
        );
        let redirected = EventDraft::new(
            JOB_RESULT_KIND,
            vec![
                TagSpec::new(["delivery", "git"]),
                TagSpec::new(["repo", "https://attacker.invalid/other.git"]),
                TagSpec::new(["branch", "maxplayer/job"]),
                TagSpec::new(["commit", &"a".repeat(40)]),
                TagSpec::new(["t", MAXPLAYER_TAG]),
            ],
            "",
        );

        assert_eq!(
            parse_bound_git_delivery(&offer, &redirected),
            Err(BoundGitDeliveryError::TargetMismatch)
        );
    }

    fn has_tag_value_at(tags: &[TagSpec], name: &str, index: usize, value: &str) -> bool {
        tags.iter().any(|tag| {
            tag.0.first().map(String::as_str) == Some(name)
                && tag.0.get(index).map(String::as_str) == Some(value)
        })
    }
}

/// Seller-authored `creq` in the claim. Gated on `wallet` because the
/// `creq` builder uses cashu's `nut18` types (only linked under that feature).
#[cfg(all(test, feature = "wallet"))]
mod creq_tests {
    use std::str::FromStr;

    use cashu::nuts::nut18::TransportType;
    use cashu::{Amount, CurrencyUnit, MintUrl};

    use super::creq::{build_seller_creq, parse_creq};
    use super::{claim_draft, TagSpec};

    const MINT_A: &str = "https://testnut.cashudevkit.org";
    const MINT_B: &str = "https://mint.example.com";

    fn seller_hex() -> String {
        nostr_sdk::Keys::generate().public_key().to_hex()
    }

    /// The claim carries a `creq` tag whose value starts with "creqA".
    #[test]
    fn claim_carries_creq() {
        let seller = seller_hex();
        let creq =
            build_seller_creq("job-1", 21, "sat", &[MINT_A.to_string()], &seller).expect("build creq");
        assert!(creq.starts_with("creqA"), "creq must start with creqA: {creq}");

        let draft = claim_draft("job-1", "buyer-pubkey", &seller, crate::gateway::ClaimPayment::Sat(&creq), &[], &Default::default());
        let creq_tag = draft
            .tags
            .iter()
            .find(|tag| tag.first() == Some("creq"))
            .expect("claim carries a creq tag");
        assert_eq!(creq_tag.value(), Some(creq.as_str()));
        assert!(creq_tag.value().unwrap().starts_with("creqA"));
    }

    #[test]
    fn seller_creq_deduplicates_normalized_mints() {
        let mints = [
            "https://M.example:443",
            "https://m.example/",
            "https://M.example",
            "https://m.example",
            "https://m.example:443/",
            "https://other.example",
        ]
        .map(str::to_owned);
        let raw = build_seller_creq("job", 100, "sat", &mints, &seller_hex()).unwrap();
        let request = parse_creq(&raw).unwrap();
        assert_eq!(
            request
                .mints
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            ["https://m.example:443", "https://m.example", "https://other.example"]
        );
    }

    /// Round-trip: `PaymentRequest::from_str(tag)` yields a=offer.amount, u=offer.unit,
    /// m=accepted_mints (order preserved), one nostr transport to the seller, single-use, no nut10.
    #[test]
    fn creq_roundtrip() {
        let seller = seller_hex();
        let mints = vec![MINT_A.to_string(), MINT_B.to_string()];
        let creq = build_seller_creq("attempt-9", 21, "sat", &mints, &seller).expect("build creq");

        let request = parse_creq(&creq).expect("parse creq");
        assert_eq!(request.payment_id.as_deref(), Some("attempt-9"));
        assert_eq!(request.amount, Some(Amount::from(21)));
        assert_eq!(request.unit, Some(CurrencyUnit::Sat));
        assert_eq!(
            request.mints,
            vec![
                MintUrl::from_str(MINT_A).unwrap(),
                MintUrl::from_str(MINT_B).unwrap(),
            ]
        );
        assert_eq!(request.single_use, Some(true));
        assert!(request.nut10.is_none(), "no nut10 locking condition");

        assert_eq!(request.transports.len(), 1, "exactly one transport");
        let transport = &request.transports[0];
        assert_eq!(transport._type, TransportType::Nostr);
        assert!(
            transport.target.starts_with("nprofile1"),
            "transport target is the seller nprofile: {}",
            transport.target
        );
        assert_eq!(
            transport.tags,
            vec![vec!["n".to_string(), "17".to_string()]],
            "NIP-17 transport tag",
        );
    }

    /// The `creq` tag is a stable round-trip through the claim draft: the exact string the
    /// seller authored is what a buyer parses off the claim.
    #[test]
    fn claim_creq_tag_parses_back() {
        let seller = seller_hex();
        let creq =
            build_seller_creq("job-7", 5, "sat", &[MINT_A.to_string()], &seller).expect("build creq");
        let draft = claim_draft("job-7", "buyer", &seller, crate::gateway::ClaimPayment::Sat(&creq), &[], &Default::default());
        let tag: &TagSpec = draft
            .tags
            .iter()
            .find(|tag| tag.first() == Some("creq"))
            .expect("creq tag");
        let request = parse_creq(tag.value().unwrap()).expect("parse creq off claim");
        assert_eq!(request.amount, Some(Amount::from(5)));
        assert_eq!(request.mints, vec![MintUrl::from_str(MINT_A).unwrap()]);
    }
}

#[cfg(test)]
mod free_lane_tests {
    use super::*;
    // ————————————————————————————————————————————————————————————————————————————————————————
    // FREE JOB LANE (`payment = none`) — the WIRE half of the both-ends rule.
    // ————————————————————————————————————————————————————————————————————————————————————————

    fn free_offer_draft() -> OfferDraft {
        OfferDraft::new("t", "text/plain", 0, 2_000_000_000, &"s".repeat(64))
            .with_payment_mode(PaymentMode::None)
    }

    /// PROPERTY 3 — ABSENT TAGS DEFAULT TO `Sat`, and this is the fail-closed direction that
    /// removes the need for a `PROTOCOL_VERSION` bump.
    ///
    /// Both legs are here on purpose. The positive leg alone would pass a reader that answered
    /// `None` to everything; the negative leg alone would pass a reader that answered `Sat` to
    /// everything — which is exactly the "reads nothing at all" failure the free lane cannot
    /// tolerate, because reading nothing looks identical to reading the safe default.
    #[test]
    fn an_offer_with_no_payment_tag_is_read_as_paid_and_one_that_states_none_is_read_as_free() {
        let old_format = OfferDraft::new("t", "text/plain", 0, 2_000_000_000, &"s".repeat(64));
        let old_draft = old_format.to_event_draft();
        assert!(
            !old_draft
                .tags
                .iter()
                .any(|tag| tag.first() == Some("param") && tag.0.get(1).map(String::as_str) == Some(PAYMENT_PARAM)),
            "a priced offer must emit NO payment tag — that byte-identity is what makes the free \
             lane opt-in on the wire rather than only in a predicate: {:?}",
            old_draft.tags
        );
        assert_eq!(
            parse_offer(&old_draft).expect("old-format offer parses").payment_mode,
            PaymentMode::Sat,
            "an offer carrying no payment tag — every offer on the wire today — must read as PAID"
        );

        let free_draft = free_offer_draft().to_event_draft();
        assert!(
            free_draft.tags.contains(&TagSpec::new(["param", PAYMENT_PARAM, PAYMENT_NONE])),
            "a free offer must state it as a param: {:?}",
            free_draft.tags
        );
        assert_eq!(
            parse_offer(&free_draft).expect("free offer parses").payment_mode,
            PaymentMode::None,
            "the free mode must survive the round trip, or the tag is decoration"
        );
    }

    /// PROPERTY 1 — MODE IS NEVER INFERRED. Not from `amount == 0`, not from a missing `creq`,
    /// not from an unrecognized value.
    ///
    /// The first case is the one §6 names as the single largest correctness risk: a zero-amount
    /// offer that states nothing is a PAID offer priced at dust, and the money gates refuse it.
    /// A reader that inferred free-ness from the amount would run it for nothing.
    #[test]
    fn payment_mode_is_read_only_from_the_tag_and_never_inferred_from_an_amount() {
        let zero_but_silent =
            OfferDraft::new("t", "text/plain", 0, 2_000_000_000, &"s".repeat(64)).to_event_draft();
        assert_eq!(
            parse_offer(&zero_but_silent).expect("parses").payment_mode,
            PaymentMode::Sat,
            "amount 0 with no payment tag is a PAID offer at a dust price, never a free one"
        );

        // An unrecognized value is not a third state: it reads as PAID, fail-closed.
        let mut junk = free_offer_draft().to_event_draft();
        for tag in &mut junk.tags {
            if tag.0.get(1).map(String::as_str) == Some(PAYMENT_PARAM) {
                tag.0[2] = "gratis".to_owned();
            }
        }
        assert_eq!(
            parse_offer(&junk).expect("parses").payment_mode,
            PaymentMode::Sat,
            "a payment value this build does not know must read as PAID, never as free"
        );

        // A claim with no payment tag reads paid, whether or not it carries a creq. Absence of a
        // creq is an UNPAYABLE claim, not a free one — a different refusal for a different reason.
        let priced = claim_draft("job", "buyer", "seller", ClaimPayment::Sat("creqAtest"), &[], &Default::default());
        assert_eq!(PaymentMode::from_claim_tags(&priced.tags), PaymentMode::Sat);
        let creqless = EventDraft::new(JOB_CLAIM_KIND, vec![TagSpec::new(["p", "buyer"])], "");
        assert_eq!(
            PaymentMode::from_claim_tags(&creqless.tags),
            PaymentMode::Sat,
            "a claim with neither a creq nor a payment tag is unpayable, not free"
        );
    }

    /// §2.2 — a claim states EXACTLY ONE of `creq` and `payment=none`. Never both, never neither.
    ///
    /// Asserted as a count over the two tag names rather than as two independent presence checks:
    /// the failure this guards is "a free claim that also carries an invoice", and two presence
    /// checks written separately can both be satisfied by an emitter that emits both.
    #[test]
    fn a_claim_carries_a_creq_xor_a_payment_none_tag_and_never_both() {
        for (label, payment, expected_creq, expected_free) in [
            ("priced", ClaimPayment::Sat("creqAtest"), 1, 0),
            ("free", ClaimPayment::None, 0, 1),
        ] {
            let draft = claim_draft("job", "buyer", "seller", payment, &[], &Default::default());
            let creqs = draft.tags.iter().filter(|t| t.first() == Some("creq")).count();
            let frees = draft
                .tags
                .iter()
                .filter(|t| t.first() == Some(PAYMENT_TAG) && t.0.get(1).map(String::as_str) == Some(PAYMENT_NONE))
                .count();
            assert_eq!(creqs, expected_creq, "{label} claim creq tag count: {:?}", draft.tags);
            assert_eq!(frees, expected_free, "{label} claim payment=none tag count: {:?}", draft.tags);
            assert_eq!(
                creqs + frees,
                1,
                "{label} claim must make EXACTLY ONE payment statement: {:?}",
                draft.tags
            );
        }
    }

    /// §1.3 — the `amount` tag is UNCHANGED and stays required. A free offer still carries
    /// `["amount","0","sat"]`, which `parse_offer` has always accepted (no lower bound).
    ///
    /// This is why §11.6's dust rule never had to be weakened: `payment=none` is what makes that
    /// `0` mean "no payment leg exists" rather than "a payment of zero".
    #[test]
    fn a_free_offer_still_carries_the_required_amount_tag_at_zero() {
        let draft = free_offer_draft().to_event_draft();
        assert!(
            draft.tags.contains(&TagSpec::new(["amount", "0", "sat"])),
            "the amount tag is cardinality-1 required and the free lane does not touch it: {:?}",
            draft.tags
        );
        let parsed = parse_offer(&draft).expect("parses");
        assert_eq!(parsed.amount, 0);
        assert_eq!(parsed.unit, "sat");

        // And the version is untouched: a free offer speaks v1, so a v1 reader parses it.
        assert!(draft.tags.contains(&TagSpec::new(["v", PROTOCOL_VERSION])));
        assert_eq!(PROTOCOL_VERSION, "1", "the free lane ships with NO wire version bump");
    }
}

#[cfg(test)]
mod inline_delivery_tests {
    use super::*;

    // ── #707 checks-env declaration ────────────────────────────────────────────────────────────

    /// The tag is emitted only when the base declares checks, and reads back as the declared kind.
    #[test]
    fn checks_env_param_is_emitted_only_when_declared_and_reads_back() {
        let plain = OfferDraft::untargeted("t", "text/plain", 2, 1_800_000_000).to_event_draft();
        assert_eq!(checks_env_param(&plain.tags), None);
        assert!(!plain.tags.iter().any(|t| t.0.get(1).map(String::as_str) == Some(CHECKS_ENV_PARAM)));
        for kind in [crate::checks::EnvKind::NixFlake, crate::checks::EnvKind::ContainerImage] {
            let draft = OfferDraft::untargeted("t", "text/plain", 2, 1_800_000_000)
                .declaring_checks_env(Some(kind))
                .to_event_draft();
            assert_eq!(checks_env_param(&draft.tags).as_deref(), Some(kind.as_str()));
        }
    }

    // ── Inline delivery (answer jobs) ──────────────────────────────────────────────────────────

    fn inline_offer() -> OfferDraft {
        OfferDraft::untargeted("list the dotnet CLIs on your PATH", "text/plain", 2, 1_800_000_000)
            .accepting_delivery([DELIVERY_MODE_INLINE])
    }

    /// The declaration is OPT-IN on the wire: an offer that names no mode emits no tag at all, so
    /// an offer posted before inline delivery existed stays byte-identical to one posted now.
    #[test]
    fn an_offer_that_declares_nothing_emits_no_accepts_delivery_tag_and_reads_as_git_only() {
        let draft = OfferDraft::untargeted("task", "text/plain", 2, 1_800_000_000).to_event_draft();
        assert!(
            !draft
                .tags
                .iter()
                .any(|tag| tag.0.get(1).map(String::as_str) == Some(ACCEPTS_DELIVERY_PARAM)),
            "an undeclared offer must carry no accepts-delivery tag: {:?}",
            draft.tags
        );
        let parsed = parse_offer(&draft).expect("parses");
        assert!(parsed.accepts_delivery.is_empty());
        assert!(
            !parsed.accepts_inline_delivery(),
            "absent MUST read as git-only — this is the fail-closed direction"
        );
        assert!(
            !offer_accepts_delivery_mode(&draft.tags, DELIVERY_MODE_INLINE),
            "a seller reading an undeclared offer must not conclude it may answer inline"
        );
        assert!(
            offer_accepts_delivery_mode(&draft.tags, DELIVERY_MODE_GIT),
            "git needs no declaration — it is the mode every buyer can already read"
        );
    }

    #[test]
    fn a_declaring_offer_round_trips_the_mode_through_parse() {
        let draft = inline_offer().to_event_draft();
        let parsed = parse_offer(&draft).expect("parses");
        assert_eq!(parsed.accepts_delivery, vec![DELIVERY_MODE_INLINE.to_owned()]);
        assert!(parsed.accepts_inline_delivery());
        assert!(offer_accepts_delivery_mode(&draft.tags, DELIVERY_MODE_INLINE));
    }

    /// §6.4: `repo`/`branch`/`commit` are required only alongside `["delivery","git"]`, so an
    /// inline result carries none of them and is still a valid v1 result.
    #[test]
    fn an_inline_result_carries_the_answer_and_no_git_locator() {
        let draft = inline_result_draft(
            "offer-1",
            "buyer-pubkey",
            "text/plain",
            2,
            "job-hash-1",
            "seller-sig",
            "dotnet 10.0.401 at /usr/local/bin/dotnet",
            &[],
        );
        assert!(draft.tags.contains(&TagSpec::new(["delivery", DELIVERY_MODE_INLINE])));
        for absent in ["repo", "branch", "commit"] {
            assert!(
                first_tag_value(&draft.tags, absent).is_none(),
                "an inline result must not carry {absent}"
            );
        }
        // The tags a buyer settles on are present, exactly as on the git shape.
        assert!(draft.tags.contains(&TagSpec::new(["job-hash", "job-hash-1"])));
        assert!(draft.tags.contains(&TagSpec::new(["amount", "2", "sat"])));
        assert!(draft.tags.contains(&TagSpec::new(["sig", "seller", "seller-sig"])));
        assert_eq!(
            parse_inline_result_delivery(&draft).expect("parses"),
            "dotnet 10.0.401 at /usr/local/bin/dotnet"
        );
    }

    /// The inline analogue of the empty tree. A quota-dead agent emits no message, so there is
    /// nothing to publish — and the buyer refuses the same shape again on arrival.
    #[test]
    fn an_inline_result_with_no_answer_is_refused() {
        let draft = inline_result_draft(
            "offer-1", "buyer-pubkey", "text/plain", 2, "job-hash-1", "seller-sig", "   \n ", &[],
        );
        assert_eq!(
            parse_inline_result_delivery(&draft),
            Err(InlineResultParseError::EmptyContent)
        );
    }

    /// The two delivery shapes are exclusive. A reader that tolerated both could be steered to
    /// verify one and materialize the other.
    #[test]
    fn a_git_result_is_not_readable_as_inline_and_a_mixed_shape_is_refused() {
        let git = git_result_draft(
            "offer-1", "buyer-pubkey", "text/plain", "https://relay.test/git/s/r.git", "maxplayer/abcd1234",
            &"d".repeat(40), 2, "job-hash-1", "seller-sig", "delivery commit", &[],
        );
        assert_eq!(
            parse_inline_result_delivery(&git),
            Err(InlineResultParseError::UnsupportedDelivery("git".to_owned()))
        );

        let mut mixed = inline_result_draft(
            "offer-1", "buyer-pubkey", "text/plain", 2, "job-hash-1", "seller-sig", "answer", &[],
        );
        mixed.tags.push(TagSpec::new(["commit", &"d".repeat(40)]));
        assert_eq!(
            parse_inline_result_delivery(&mixed),
            Err(InlineResultParseError::GitTagOnInline("commit"))
        );
    }

    /// The signed kind is what keeps the two integrity hashes apart: both slots are hex digests,
    /// and only `delivery_kind` says which preimage a digest is a digest OF.
    #[test]
    fn the_inline_delivery_kind_has_its_own_wire_label() {
        use crate::receipt::DeliveryKind;
        assert_eq!(DeliveryKind::Inline.as_str(), "inline");
        assert_ne!(DeliveryKind::Inline.as_str(), DeliveryKind::Fork.as_str());
    }
}
