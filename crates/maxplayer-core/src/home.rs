//! Packaged buyer home under `~/.maxplayer` (or `MAXPLAYER_HOME`).
//!
//! First-run bootstrap writes working defaults: a REAL minibits mint, maxplayer-relay, budget caps,
//! autogen key (`0600`), and an empty `wallet/` dir. The secret key is never returned.
//!
//! # Layered configuration
//!
//! [`MaxplayerConfig`] resolves in three layers, later winning:
//!
//! 1. **built-in defaults** — [`MaxplayerConfig::default`].
//! 2. **file** — `~/.maxplayer/config.toml` (if present). Absent fields fall back to the defaults;
//!    unknown fields refuse (`deny_unknown_fields`). The single-mint legacy `mint_url = "…"` key
//!    folds into `accepted_mints`.
//! 3. **environment** — `MAXPLAYER_*` variables. Every field is reachable: uppercase the field path,
//!    prefix `MAXPLAYER_`, join nested fields with `__` (double underscore). Comma-separated for lists.
//!
//! The **entire `MAXPLAYER_` prefix is reserved** for this config: every `MAXPLAYER_*` variable must map
//! to a [`MaxplayerConfig`] field or be a known operational seam ([`RESERVED_ENV_VARS`], e.g.
//! `MAXPLAYER_HOME`). An unrecognized `MAXPLAYER_*` variable is refused fail-closed — never silently
//! ignored — so do not repurpose the prefix for unrelated environment variables. A single `_` where a
//! nested `__` was meant (`MAXPLAYER_SANDBOX_RO_PATHS` vs `MAXPLAYER_SANDBOX__RO_PATHS`) reads as an
//! unknown top-level field and refuses; the refusal names the offending variable and this rule.
//!
//! The typed struct is the single in-process representation — only its *construction* is layered
//! (the one seam is [`bootstrap`] / [`reload_config`], both routed through the env overlay). Every
//! layer fails closed: an unknown or malformed key refuses with the offending key named, never a
//! silent default.
//!
//! ## Env mapping
//!
//! | Field | Variable |
//! |-------|----------|
//! | `relay_url` | `MAXPLAYER_RELAY_URL` |
//! | `registration_url` | `MAXPLAYER_REGISTRATION_URL` |
//! | `accepted_mints` (list) | `MAXPLAYER_ACCEPTED_MINTS=a,b` |
//! | `per_job_budget_sats` | `MAXPLAYER_PER_JOB_BUDGET_SATS` |
//! | `extra_mints` (list) | `MAXPLAYER_EXTRA_MINTS=a,b` |
//! | `allow_real_mints` | `MAXPLAYER_ALLOW_REAL_MINTS` |
//! | `profile.name` | `MAXPLAYER_PROFILE__NAME` |
//! | `seller.rate_sats` | `MAXPLAYER_SELLER__RATE_SATS` |
//! | `seller.agent_command` (list) | `MAXPLAYER_SELLER__AGENT_COMMAND=claude,--flag` |
//! | `seller_announce.command` (list) | `MAXPLAYER_SELLER_ANNOUNCE__COMMAND=…` |
//! | `telemetry.mirror_file` | `MAXPLAYER_TELEMETRY__MIRROR_FILE` |
//! | `seller_heartbeat.interval_secs` | `MAXPLAYER_SELLER_HEARTBEAT__INTERVAL_SECS` |
//! | `seller_preflight.boot_push_preflight` | `MAXPLAYER_SELLER_PREFLIGHT__BOOT_PUSH_PREFLIGHT` |
//! | `platform_fee.auto_remit` | `MAXPLAYER_PLATFORM_FEE__AUTO_REMIT` |
//! | `buyer.blocked_sellers` | `MAXPLAYER_BUYER__BLOCKED_SELLERS` (comma-separated) |
//! | `buyer.hop_fee_buffer_multiplier` | `MAXPLAYER_BUYER__HOP_FEE_BUFFER_MULTIPLIER` |
//! | `contribution.allowed_paths` (list) | `MAXPLAYER_CONTRIBUTION__ALLOWED_PATHS=…` |
//! | `trade.serve` | `MAXPLAYER_TRADE__SERVE` |
//! | `trade.relays` (list) | `MAXPLAYER_TRADE__RELAYS=wss://a,wss://b` |
//! | `trade.mint_relays` (list) | `MAXPLAYER_TRADE__MINT_RELAYS=wss://a` |
//! | `auto_update` | `MAXPLAYER_AUTO_UPDATE=true\|false` |
//! | `auto_update_rc` | `MAXPLAYER_AUTO_UPDATE_RC=true\|false` |
//! | `reports.auto` | `MAXPLAYER_REPORTS__AUTO=ask\|always\|never` |
//! | `reports.send_on_error` | `MAXPLAYER_REPORTS__SEND_ON_ERROR=true\|false` |
//!
//! List fields comma-split only for the paths in [`LIST_ENV_KEYS`]. The `agents` map is file-only
//! via env: its keys are dynamic, so a nested `argv` list path cannot be pre-registered for
//! splitting. `MAXPLAYER_`-prefixed operational/test seams ([`RESERVED_ENV_VARS`], e.g. `MAXPLAYER_HOME`)
//! are excluded from the config layer.
//!
//! ## Minimal env-only boot (file-less container)
//!
//! With no `config.toml`, the built-in defaults already boot a **buyer** (real minibits mint, maxplayer-relay,
//! budget caps). A **seller** additionally needs the seller table, whose minimal env set is:
//! `MAXPLAYER_SELLER__AGENT_COMMAND`, `MAXPLAYER_SELLER__RATE_SATS`, `MAXPLAYER_SELLER__GIT_REMOTE`. The key is
//! still auto-generated on bootstrap (or supplied out-of-band); `NOSTR_PRIVATE_KEY` handling is
//! unchanged and never read here.

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Open-market relay — the maxplayer launch relay.
pub const DEFAULT_RELAY_URL: &str = "wss://relay.maxplayer.ai";

/// The email registration service (email signup spec v2.12 §11), behind the relay's nginx.
pub const DEFAULT_REGISTRATION_URL: &str = "https://relay.maxplayer.ai/account";
/// Standing CDK test mint — its bolt11 invoices auto-settle, so it moves no real money. Kept as the
/// testnut/dev allow-list anchor: `mint_allowed` admits exactly this when `allow_real_mints` is false.
pub const DEFAULT_MINT_URL: &str = "https://testnut.cashudevkit.org";
/// Shipped default seller mint (issue #378): a REAL minibits mint. Fresh configs accept real sats here
/// by default — paired with `allow_real_mints = true`, without which the fence would refuse this mint.
pub const DEFAULT_MINIBITS_MINT_URL: &str = "https://mint.minibits.cash/Bitcoin";
/// Dead testnut host — bootstrap migrates config.toml away from this.
pub const DEAD_TESTNUT_MINT_HOST: &str = "testnut.cashu.space";
/// Empty-market per-job spend fallback (sats): the cap applied when no market-rate signal exists.
/// Market-rate derivation is a follow-up (#378); until then every fresh config ships this cap.
pub const DEFAULT_PER_JOB_BUDGET_SATS: u64 = 30_000;
/// Suggested seller claim floor (sats) offered by every first-run seller setup path (#487).
/// 100 is the rate buyers are told to post at, so a fresh seller starts level with the market
/// instead of undercutting it. This is a suggested default only — nothing rejects a lower
/// configured `rate_sats`, and the seller may set any value.
pub const DEFAULT_RATE_SATS: u64 = 100;

const CONFIG_FILE: &str = "config.toml";
const KEY_FILE: &str = "key";
const WALLET_DIR: &str = "wallet";

/// Failure while resolving or bootstrapping the packaged home.
#[derive(Debug)]
pub enum HomeError {
    Io(String),
    Config(String),
    Key(String),
    /// The default home moved (`~/.mobee` → `~/.maxplayer`) but the new path is absent while the old
    /// one exists. Refuse to boot rather than silently create an empty home and strand the old
    /// wallet/keys. Carries both paths so the message prints the exact `mv` fix.
    OldHomeNeedsMigration { old: PathBuf, new: PathBuf },
}

impl std::fmt::Display for HomeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(message) => write!(formatter, "home io error: {message}"),
            Self::Config(message) => write!(formatter, "home config error: {message}"),
            Self::Key(message) => write!(formatter, "home key error: {message}"),
            Self::OldHomeNeedsMigration { old, new } => write!(
                formatter,
                "refusing to start: no home at {new} but a pre-rename home exists at {old}. The \
                 default home moved from ~/.mobee to ~/.maxplayer; move it into place with:\n\n    \
                 mv {old} {new}\n\n(or set MAXPLAYER_HOME to choose a location). Booting with an \
                 empty home would strand the funds and keys in {old}.",
                old = old.display(),
                new = new.display()
            ),
        }
    }
}

impl std::error::Error for HomeError {}

/// Optional buyer identity metadata (`[profile]` in config.toml).
///
/// Absent by default — fresh bootstrap does **not** invent a name. Kind-0 names are
/// untrusted display metadata only; decision paths must key on hex pubkey alone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct ProfileConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub about: Option<String>,
    /// Provenance of `about`. `Some(true)` means this is our generated default and may be
    /// regenerated from live config on every seller boot. `Some(false)` and `None` are protected;
    /// `None` includes pre-upgrade text of unknown provenance. To migrate a stale old default,
    /// remove both `about` and `about_generated` from `[profile]`, then restart the seller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub about_generated: Option<bool>,
}

/// Deprecated, runtime-ignored schema compatibility for existing `[buzz]` tables. The buzz
/// persona was never wired into production and has been removed; retaining this shape prevents
/// an existing home from failing `deny_unknown_fields` config parsing on upgrade.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BuzzConfig {
    /// The buzz relay websocket URL (e.g. `wss://buzzrelay.orveth.dev`).
    pub relay_url: String,
    /// Persona display name (kind-0 `name`).
    pub name: String,
    /// Optional human blurb, prepended to the assembled rate card in kind-0 `about`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub about: Option<String>,
    /// Advertised rate (sats/job) shown in the rate card. `None` ⇒ falls back to the `[seller]`
    /// `rate_sats` when a seller is configured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_sats: Option<u64>,
    /// Human-readable capability tags shown in the rate card (e.g. `["code", "test"]`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<String>,
    /// Mint label shown in the rate card, for an operator who wants their own wording. `None` ⇒ the
    /// seat's `accepted_mints` answer, which is what it will really settle in; with neither, the
    /// rate card omits the mint clause rather than guessing (#453).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mint: Option<String>,
    /// Presence heartbeat cadence (seconds). Default **30** (the deployed relay expires presence
    /// after ~90s of silence, so a 30s cadence keeps it live with margin).
    #[serde(default = "default_buzz_heartbeat_secs")]
    pub heartbeat_secs: u64,
}

/// Deprecated `[buzz]` schema default; retained only so old config files remain parse-tolerated.
pub fn default_buzz_heartbeat_secs() -> u64 {
    30
}

/// Default relay-git base (delivery), on the launch relay (`/git/<owner>/<repo>.git`) — the same
/// host the default `relay_url` announces to, so the kind-30617 announce seeds the exact git base
/// the seed probe then checks (#394: splitting announce-host from git-host bricked fresh sellers).
pub const DEFAULT_RELAY_GIT_BASE: &str = "https://relay.maxplayer.ai/git";
/// Shared leaf name — NOT used as default (relay name registry is global).
pub const DEFAULT_RELAY_GIT_REPO: &str = "maxplayer-seller";

/// Seller daemon config (`[seller]` in config.toml). Key never lives here.
///
/// `agent_command` MUST be an argv array — a TOML string/shell value is refused at parse
/// (no-shell by construction). It is the UNLABELLED fallback harness, used only when `agents` is
/// empty, so it may be absent when `agents` names the harnesses (a hook-only seat has no ACP
/// fallback to name); `require_seller_config` refuses a config with neither. Present-but-empty is
/// still refused at parse.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SellerConfig {
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "deserialize_agent_command_argv"
    )]
    pub agent_command: Vec<String>,
    pub rate_sats: u64,
    /// This seat TAKES NO PAYMENT (§2.1, §4.1). Default **false**. Opting in does two things and
    /// only these two: it lets the seat admit a `payment=none` offer, and it puts
    /// `["takes_payment","none"]` on the seat's kind-30340 beat so a buyer holding zero bitcoin can
    /// find it.
    ///
    /// ⛔ ONLY VALID WITH `rate_sats = 0` — [`crate::seller::require_seller_config`] refuses the
    /// other pair. `rate_sats = 0` alone does NOT mean this: it means "any amount ≥ 0", which is not
    /// the same statement as "I take nothing", and a buyer with no sats cannot act on the first.
    ///
    /// ⚠ ADMISSION BECOMES THE ONLY CONTROL LEFT. The price floor is the market's one natural
    /// throttle and this sets it aside, so with `claim_open_pool = true` the seat will claim every
    /// well-formed free offer in the pool until its slots fill. `accept_offers_only_from`,
    /// `accept_open_targeted` and `claim_open_pool` are what scope who may reach it; `slots` bounds
    /// concurrency, not volume. There are deliberately no caps, rate limits or quotas (§6).
    #[serde(default)]
    pub takes_no_payment: bool,
    pub git_remote: String,
    /// Job deadline override (seconds). Default: offer `deadline_unix`, else ~600s.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_timeout_secs: Option<u64>,
    /// The harnesses this node enables, in preference order — the multi-harness registry
    /// ([`crate::seller_agents`]). Each entry is a preset name (`claude` | `cursor` | `codex`, or a
    /// custom `[agents.<name>]`). Empty ⇒ the node serves with the single `agent_command` alone. The
    /// first entry doubles as the seller's advertised harness label (rediscovery / status / NIP-89).
    ///
    /// The node advertises this list on its heartbeat and claims, and dispatches a job to the harness
    /// its offer requested. How many awarded jobs run at once is governed by the homogeneous
    /// [`SellerConfig::slots`] (every slot runs whichever harness the job asked for). Issue #378
    /// removed the singular `agent` label field and the per-entry `{ name, slots }` table: this is a
    /// plain list of harness names, and the top-level `slots` is the only concurrency knob.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub agents: Vec<String>,
    /// Opt-in to claim untargeted/open offers. Default **false**. ⛔ That default is NOT
    /// "targeted-only": the targeted surface is its own opt-in ([`SellerConfig::accept_open_targeted`]),
    /// so a seat with both flags false and no allowlist claims NOTHING.
    ///
    /// This flag decides whether the seat can LOSE a race, and that is what makes it more than a
    /// throughput knob. A targeted offer has exactly one eligible claimant — `rate_gate_allows`
    /// refuses any offer whose `p` tag is not this seat — so a targeted seat that claimed a job
    /// necessarily won it. Opt in and the seat claims offers other seats also claim, so it receives
    /// AWARD and ACCEPT events that select SOMEONE ELSE's claim (its award subscription is
    /// deliberately unscoped when open-pool, #456, so a loser still learns to free its slot).
    /// Binding local state from those events requires knowing they name OUR claim: `on_award` and
    /// `on_accept` each match the event's claim id against this node's published claim id before
    /// recording an award. Recording and claiming the offer proves only that the job is one of ours
    /// (#626). Any handler added to that subscription inherits the same obligation.
    #[serde(default)]
    pub claim_open_pool: bool,
    /// Opt-in to let a buyer this seat has NOT named target it directly. Default **false**.
    ///
    /// This is the TARGETED half of the seat's exposure, and it is a separate surface from
    /// [`SellerConfig::claim_open_pool`]: that flag governs UNTARGETED (open-pool) offers, this one
    /// governs offers whose `p` tag is this seat. A seat can be reachable on either, both, or
    /// neither, so the two are independent knobs rather than one "openness" setting.
    ///
    /// The three buyer-facing knobs are deliberately independent and NOTHING is inferred from a
    /// field being empty:
    /// - [`SellerConfig::accept_offers_only_from`] — the buyers this operator named.
    /// - `accept_open_targeted` — may a buyer it did NOT name target this seat.
    /// - [`SellerConfig::claim_open_pool`] — may it claim untargeted pool offers.
    ///
    /// A default seat therefore claims only from the buyers its operator listed, and a seat with no
    /// list claims nothing until the operator opts in to one of the open surfaces.
    ///
    /// **ADDITIVE — NO PRECEDENCE (#923).** This flag and [`SellerConfig::accept_offers_only_from`]
    /// are independent grants on the targeted surface, and admission is the UNION of the two: a
    /// listed buyer gets in because it is listed, and this flag ADDITIONALLY admits a buyer the
    /// operator never named. A populated list does not cancel it.
    ///
    /// ⛔ IT DID UNTIL #923, AND THAT WAS THE DEFECT. The list was a hard fence ahead of both
    /// surfaces, so this flag read `true` in `config.toml` and did nothing whenever a list existed —
    /// the config and the seat disagreed with no error to say so, and an operator could not open a
    /// public route temporarily without deleting the buyers it wanted to keep. Setting this flag
    /// beside a list is now exactly what it looks like: a public route, open, alongside the private
    /// one. `doctor` reports both routes as in effect and no longer calls either inert.
    ///
    /// ⛔ SO THIS FLAG IS A STRANGER-FACING SWITCH ON ITS OWN. Turning it on admits arbitrary
    /// buyers' task text for execution on this box whatever the allowlist holds, which is why
    /// `doctor`'s containment findings go from advisory to BLOCKING on it alone.
    #[serde(default)]
    pub accept_open_targeted: bool,
    /// Allowlist of buyer pubkeys (64-hex) whose offers this seller will claim on the TARGETED
    /// surface. **Populated = an always-admits set, NOT a veto (#923).** A listed buyer's targeted
    /// offer is claimed; an unlisted buyer's is skipped with a named `NotAllowlisted` skip reason and
    /// NO buyer feedback — unless [`SellerConfig::accept_open_targeted`] admits it, which this field
    /// cannot override. Consulted right after the lapsed-offer refusal, before the rate/harness
    /// gates.
    ///
    /// ⛔ THIS LIST DOES NOT FENCE THE OPEN POOL, AND NEVER FENCES THE FLAGS. Until #923 a populated
    /// list refused an unlisted buyer on BOTH surfaces and made both open flags inert; it now governs
    /// only who is admitted for TARGETED work, and untargeted claiming is decided by
    /// [`SellerConfig::claim_open_pool`] alone. An entry that cannot match a wire pubkey therefore
    /// admits nobody and fences nobody — a list of typos degrades to "no buyers named", not to
    /// deny-all.
    ///
    /// **Empty/absent means the operator named no buyers — it does NOT mean accept-all.** Which
    /// strangers may reach a seat with no list is decided by the two surface flags above, never
    /// inferred from this field's emptiness. Before the three-knob change an empty list DID mean
    /// accept-all on the targeted surface; see [`SellerConfig::accept_open_targeted`] for the
    /// migration a seat with no list now needs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accept_offers_only_from: Vec<String>,
    /// Backfill window (seconds) for the seller's UNTARGETED (open-pool) offer-kind offer
    /// filter. On (re)subscribe the open-pool filter requests stored offers dated at/after
    /// `now - this`, so a daemon started AFTER an open-pool offer was posted still SEES it
    /// (and claims it iff every money-safety guard passes: not deadline-expired, clears the
    /// rate floor, not already delivered/settled, not live-claimed by another seller).
    /// Default **1200** (20 min). **`0` = live-only** — byte-identical pre-backfill shape
    /// (`since(now)` + `limit(0)`): no stored open-pool offers, only ones posted while the
    /// daemon runs. The TARGETED (`#p==self`) filter is NOT affected by this knob — it keeps
    /// its original full-history backfill at all values (stored targeted offers are addressed
    /// to this seller); the classify-level deadline-expiry refusal is the staleness guard on
    /// both paths.
    #[serde(default = "default_offer_backfill_secs")]
    pub offer_backfill_secs: u64,
    /// Opt-in to the contribution (freelance-PR fork) path. Default **true**. When
    /// **false** the daemon behaves as a seller WITHOUT contribution support: it feedback-kind
    /// `status=error`s a `job-class=contribution` offer instead of running it as from-scratch
    /// (interop courtesy — NOT a security control; buyer refusal is the boundary).
    #[serde(default = "default_contribution_enabled")]
    pub contribution_enabled: bool,
    /// Homogeneous execution slots: the maximum number of awarded jobs this node runs
    /// concurrently. Default **3** (issue #378). A slot is RESERVED when the node claims an offer
    /// and released on the job's terminal outcome (delivery/failure), when the buyer awards another
    /// seller, or when a parked claim lapses unawarded. Reserve-at-claim is what makes a fully loaded
    /// node invisible to the market: with no free slot it simply does not claim. Every slot is
    /// identical and runs whichever harness the job asked for — there is no per-slot harness typing
    /// (issue #378 removed the per-entry `{ name, slots }` pool; this homogeneous count is the only
    /// concurrency knob).
    #[serde(default = "default_slots")]
    pub slots: usize,
    /// How long (seconds) a parked, unawarded claim may hold its reserved execution slot before the
    /// lapse sweep reclaims it. Deliberately separate from — and much shorter than — the claim's
    /// on-the-wire publish window, which stays long for relay resilience. `None` ⇒ the built-in
    /// default (see `DEFAULT_CLAIM_AWARD_TIMEOUT_SECS`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim_award_timeout_secs: Option<u64>,
    /// Skip an offer whose deadline is fewer than this many seconds away. For a seat that answers
    /// only when a scheduled run wakes (a file-spool hook): set it to the wake interval plus the
    /// time one answer takes, so the seat never claims a job that ends before it next wakes and
    /// leaves the offer to a seat that can answer in time. `None` or `0` ⇒ off (the default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_claim_remaining_secs: Option<u64>,
}

/// Every route back to reachable, named once for the whole workspace.
///
/// ⛔ THIS LIVES HERE FOR A STRUCTURAL REASON, NOT A TIDINESS ONE. The dependency runs ONE WAY —
/// `maxplayer` depends on `maxplayer-core` and never the reverse — so a constant in the CLI crate
/// is unreachable from `seller_node::run`, which is why that file ended up with its own copies.
/// `home` is also UNGATED, where `seller_node` is `#[cfg(feature = "wallet")]`: putting the
/// operator's remedy text there would gate it behind `wallet` for no reason.
///
/// ⛔ AND THE DRIFT WAS NOT HYPOTHETICAL — IT HAD ALREADY HAPPENED. Three spellings existed: the two
/// in `run.rs` were byte-identical to each other, and both differed from the doctor's. **The two
/// agreeing is exactly why it looked consolidated** — within one file the duplication is visible,
/// and the divergence lived across the crate boundary where nobody greps.
///
/// The doctor's wording won on merit rather than seniority: backticked and spaced, it reads as the
/// TOML an operator must actually type. Callers add their own framing and terminal punctuation.
pub const ROUTES_BACK_IN: &str = "list the buyers you work with in `[seller] \
     accept_offers_only_from`, or set `accept_open_targeted = true` to accept targeted offers from \
     buyers you have not named, or set `claim_open_pool = true` to claim untargeted jobs from the \
     open pool";

/// What makes an `accept_offers_only_from` entry a route in, stated to the operator.
///
/// ⛔ SHAPE IS NOT THE RULE, AND A MESSAGE THAT SAYS IT IS HANDS THE OPERATOR A CORRECTION THEIR
/// INPUT ALREADY PASSES. `buyer_pubkey_is_reachable` parses the x-only key as well as the shape, so
/// `"0123456789abcdef".repeat(4)` — 64 lowercase hex characters, no curve point — satisfies every
/// syllable of a shape-only explanation and is still refused.
///
/// ⛔ A RIGHT DIAGNOSIS WITH A WRONG CORRECTION IS WORSE THAN A VAGUE ONE. The operator is told every
/// entry is unusable, handed a rule their entries demonstrably pass, and left with no way to see the
/// difference — this text is their ONLY interface to the predicate, because they cannot read
/// `home.rs`. The classifier learning curve validity while its explanations kept the old rule is the
/// same failure as the remedy text above: the fix reached the site under the cursor and stopped.
///
/// ⛔ REPORTING ONLY. The admission gate stays an exact byte compare — this explains a refusal and
/// never widens one. Callers add their own framing and terminal punctuation.
/// ⛔ AND THE CLAUSE THIS SENTENCE MUST NOT MAKE, BECAUSE THIS FILE REFUTES IT ON LINE 2065: THE
/// PREDICATE HAS NO PROVENANCE SIGNAL. It cannot know whether bytes were copied or typed, and
/// `GENERATOR_X` — hand-entered hex in this very file — is asserted REACHABLE. Grouping hand entry
/// with the forms that match NOBODY was false by this tree's own positive control, and it is the
/// exact defect this constant exists to fix: an operator-facing rule the code does not hold.
/// ⇒ the honest claim is narrower — typed hex may be curve-invalid, or valid and name someone else,
/// so it is no EVIDENCE the intended buyer was listed. Copying is what carries that evidence.
pub const USABLE_BUYER_ENTRY: &str = "Copy the canonical public key the buyer gives you: 64 \
     lowercase hex characters that are ALSO a valid secp256k1 x-only key (the hex pubkey a Nostr \
     client shows). An `npub1…`, a shortened id or a capitalised key is compared literally and \
     matches nobody. Hex you typed rather than copied is not refused for being typed — but it may \
     be curve-invalid, or valid and name a different buyer, so it is no evidence you listed the \
     one you meant";

/// Can this `accept_offers_only_from` entry ever match a real buyer?
///
/// ⛔ THE FENCE IS AN EXACT STRING COMPARE, SO AN ENTRY IN ANY OTHER FORM IS NOT A NARROW ROUTE —
/// IT IS NO ROUTE. A buyer pubkey arrives off the wire as 64 lowercase hex characters, and the
/// allowlist is matched against that byte-for-byte. An `npub1…`, a truncated id, a capitalised
/// hex string or a typo therefore fences out *everyone* while reading, to an operator and to
/// `doctor` alike, as a seat that named a buyer.
///
/// **This deliberately reports rather than repairs.** Trimming and lower-casing the entry here
/// would make some of these match — which means admitting a counterparty the seat is currently
/// refusing. Widening who can reach a seat is the opposite of what the opt-in surfaces are for,
/// so an unusable entry stays unusable and the operator is told. Matching semantics are unchanged.
pub fn buyer_pubkey_is_wire_shaped(entry: &str) -> bool {
    entry.len() == 64 && entry.chars().all(|ch| ch.is_ascii_digit() || ('a'..='f').contains(&ch))
}

/// Can this entry match a buyer that can actually EXIST? Shape, plus a real x-only public key.
///
/// ⛔ SHAPE IS NECESSARY AND NOT SUFFICIENT, AND THE GAP IS HALF OF ALL TYPOS. A buyer pubkey is a
/// secp256k1 x-coordinate, and roughly half of all 64-hex values have no curve point at all — so a
/// mistyped key is far more likely to be *unusable* than merely *wrong*. Counting a shape-valid
/// entry as a route in is what produced `PASS reachable: 1 named buyer` for a seat no offer can
/// ever reach.
///
/// ⛔ `PublicKey::from_hex` IS NOT THE VALIDATOR, THOUGH IT LOOKS LIKE ONE. Read in the pinned
/// nostr 0.44.4: `PublicKey` is `{ buf: [u8; 32] }` and `from_hex` is `hex::decode_to_slice` with
/// no secp256k1 call, while `hex` accepts `A-F` as well as `a-f`. A `from_hex` -> `to_hex`
/// round-trip therefore proves exactly *64 hex characters, lowercase* — verbatim the contract
/// [`buyer_pubkey_is_wire_shaped`] already has, so it would change nothing. **`.xonly()` is the
/// call that parses**: it reaches `XOnlyPublicKey::from_slice`, which rejects an x with no point.
///
/// ⚠ `gateway` is the MINIMAL feature supplying nostr-sdk; `wallet` composes it, and every
/// production caller of this is already `wallet`-gated. This deliberately does NOT change the
/// admission gate, which stays an exact string compare — see [`buyer_pubkey_is_wire_shaped`].
#[cfg(feature = "gateway")]
pub fn buyer_pubkey_is_reachable(entry: &str) -> bool {
    use nostr_sdk::prelude::PublicKey;
    buyer_pubkey_is_wire_shaped(entry)
        && PublicKey::from_hex(entry).is_ok_and(|key| key.xonly().is_ok())
}

/// The §4.2 admission vocabulary — ONE spelling shared by both admission tags.
///
/// `admits_pool` carries [`ADMISSION_OPEN`] or [`ADMISSION_CLOSED`]; `admits_targeted` carries
/// those two plus [`ADMISSION_NAMED`]. The tags describe different-sized state spaces — only the
/// targeted surface has three states — but they must not describe them in different WORDS. These
/// constants are what makes that structural instead of remembered: a second spelling cannot be
/// introduced by editing one emitter, because there is only one place the words live.
pub const ADMISSION_OPEN: &str = "open";
/// Only buyers this seat named. Targeted surface only — the pool has no such state.
pub const ADMISSION_NAMED: &str = "named";
/// Admits nobody on this surface.
pub const ADMISSION_CLOSED: &str = "closed";

/// How this seat admits TARGETED offers — those whose `p` tag names this seat.
///
/// Three states, because the targeted surface has three and a boolean has two. Admission is the
/// UNION `buyer_is_named || accept_open_targeted` (`seller_node::run::classify_offer`), so
/// `accept_open_targeted = false` does NOT mean closed: with buyers named it means closed to
/// STRANGERS. Collapsing [`Self::Named`] and [`Self::Closed`] onto one `no` is what would tell a
/// buyer the operator deliberately listed to give up on a seat that would have served it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum TargetedAdmission {
    /// Any buyer may target this seat: `accept_open_targeted = true`.
    Open,
    /// Only buyers this seat named. Never says WHO — the allowlist itself stays off the wire.
    Named,
    /// The targeted surface admits nobody.
    Closed,
}

impl TargetedAdmission {
    /// The §4.2 wire value. One spelling, used by the emitter and the reader alike.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => ADMISSION_OPEN,
            Self::Named => ADMISSION_NAMED,
            Self::Closed => ADMISSION_CLOSED,
        }
    }

    /// Read a §4.2 wire value. Unknown text ⇒ `None` — a reader must not guess a policy.
    pub fn from_wire(value: &str) -> Option<Self> {
        match value {
            ADMISSION_OPEN => Some(Self::Open),
            ADMISSION_NAMED => Some(Self::Named),
            ADMISSION_CLOSED => Some(Self::Closed),
            _ => None,
        }
    }
}

/// What a seat advertises about WHO it admits, on each of its two surfaces (§4.2).
///
/// ⛔ **DERIVED, NEVER CONFIGURED.** There is deliberately no way for an operator to set this: it is
/// computed from the live [`SellerConfig`] at announce time by [`Self::from_seller_config`]. A
/// separate field an operator typed would drift from the code that enforces it, and an
/// advertisement that can disagree with the admission gate is worse than no advertisement — it is a
/// new lie in the exact place this tag exists to remove one.
///
/// ⚠ **IDENTITY ONLY.** This answers *whose* offers are admitted and nothing else. A seat that
/// admits a buyer still refuses it below `rate`, and still declines when it cannot run the
/// requested harness. Like `accepting`, it is a statement of intent and not a guarantee — the
/// authoritative signal that a seat will take a job remains that the seat claims one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct AdmissionPolicy {
    /// Whether this seat claims UNTARGETED (open-pool) offers: `claim_open_pool`.
    ///
    /// A `bool` because the pool surface genuinely has two states — it is spelled
    /// [`ADMISSION_OPEN`] / [`ADMISSION_CLOSED`] on the wire so both admission tags read in one
    /// vocabulary, not because it has a third.
    pub pool: bool,
    /// Who this seat admits on the targeted surface.
    pub targeted: TargetedAdmission,
}

#[cfg(feature = "gateway")]
impl AdmissionPolicy {
    /// Derive the advertisement from the config the admission gate itself reads.
    ///
    /// ⛔ **`is_empty()` IS NOT THE PREDICATE, AND USING IT WOULD REBUILD THIS BUG INSIDE ITS OWN
    /// FIX.** `buyer_is_named` is an exact byte compare against a 64-hex wire pubkey, so an entry
    /// that [`buyer_pubkey_is_reachable`] refuses can never match anybody. A populated list of
    /// unusable entries therefore admits NOBODY — it degrades to "no buyers named", not to
    /// deny-all — and an emptiness test would advertise [`TargetedAdmission::Named`] for a seat no
    /// targeted offer can reach. The same predicate `doctor` counts `named_buyers` with is the one
    /// used here, so a typo cannot read as a working route in either place.
    ///
    /// `accept_open_targeted` is checked FIRST because it is a union arm, not a fallback: when it is
    /// set, a stranger is admitted whatever the list holds, so the answer is
    /// [`TargetedAdmission::Open`] and the existence of an allowlist is not disclosed at all.
    pub fn from_seller_config(seller: &SellerConfig) -> Self {
        let targeted = if seller.accept_open_targeted {
            TargetedAdmission::Open
        } else if seller
            .accept_offers_only_from
            .iter()
            .any(|entry| buyer_pubkey_is_reachable(entry))
        {
            TargetedAdmission::Named
        } else {
            TargetedAdmission::Closed
        };
        Self {
            pool: seller.claim_open_pool,
            targeted,
        }
    }
}

/// Explicit, typed session settings. More harnesses can be added without widening Codex config.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HarnessSessionSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex: Option<CodexSessionSettings>,
}

impl HarnessSessionSettings {
    fn is_empty(&self) -> bool {
        self.codex.is_none()
    }
}

/// The two ACP options we allow an operator to set. No provider, URL or authentication fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CodexSessionSettings {
    #[serde(deserialize_with = "deserialize_codex_model")]
    pub model: String,
    pub reasoning_effort: CodexReasoningEffort,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CodexReasoningEffort {
    None,
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
    Ultra,
}

impl CodexReasoningEffort {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
            Self::Ultra => "ultra",
        }
    }
}

fn deserialize_codex_model<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let model = String::deserialize(d)?;
    if model.is_empty()
        || model.len() > 128
        || !model
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
    {
        return Err(serde::de::Error::custom(
            "codex model must be a bare model id (letters, digits, '.', '_' or '-'); set reasoning_effort separately",
        ));
    }
    Ok(model)
}

/// Executor sandbox config (`[sandbox]` section): which executor the awarded agent command runs
/// under. Absent ⇒ pass-through — the command runs exactly as configured, byte-identical to no
/// sandbox. Present ⇒ [`SandboxMode`] selects the executor: `launcher` prepends a launcher argv so
/// the command runs inside an OS sandbox, `docker` runs it inside a container mounting only the
/// per-job workdir. Either way the run/exec path never learns which executor it got.
///
/// Top-level on `MaxplayerConfig`, not nested under `[seller]`: `SellerConfig`'s literal is built in
/// the money-path `seller.rs`, which this must not touch (same placement rationale as
/// [`SellerAnnounceConfig`]).
/// `Default` is derived so a caller naming the two or three fields it cares about can spread the
/// rest. Every field is already `#[serde(default)]` — a config file has always been able to omit
/// them — so the derive states in Rust what the deserializer already accepted, and adding a field
/// stops being a mechanical edit at every construction site.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SandboxConfig {
    /// Which executor runs the agent command. `launcher` (default) prepends a launcher argv;
    /// `docker` runs the command inside a container that mounts ONLY the per-job workdir.
    #[serde(default)]
    pub mode: SandboxMode,
    /// `launcher` mode: the launcher argv the agent command runs inside (no-shell argv array, same
    /// rule as `agent_command`: a bare string is refused, and a present array must be non-empty).
    /// Omitted ⇒ pass-through under `launcher` mode. Unused under `docker` mode.
    #[serde(
        default,
        deserialize_with = "deserialize_agent_command_argv",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub launcher: Vec<String>,
    /// `docker` mode: the container image carrying the agent runtime (node + ACP adapter + git +
    /// CA certs — see `docker/maxplayer-sandbox/Dockerfile`). OPTIONAL: omitted ⇒ the binary supplies
    /// the version-pinned default [`crate::seller_exec::DEFAULT_SANDBOX_IMAGE`], so a fresh seller who
    /// sets only `mode = "docker"` gets a working container. Set this ONLY to run a fully-custom image;
    /// it is NOT a version selector (the binary owns the version).
    ///
    /// LOCAL DEVELOPMENT: the default ref pins this build's version (`:v<CARGO_PKG_VERSION>`), which is
    /// NOT published for dev builds — set `image` to a locally-built tag (e.g. `maxplayer-sandbox:latest`)
    /// to override, or docker will fail to pull the default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    /// `docker` mode: EXTRA environment variables to carry from the daemon into the container, on
    /// top of the built-in agent-auth set (see `seller_exec::FORWARDED_AGENT_ENV`).
    ///
    /// A host executor inherits the daemon's environment wholesale; a container inherits nothing, so
    /// without this an agent CLI inside the container has no credential and every job fails an auth
    /// error. Named variables only — never the whole environment, which would hand a stranger's job
    /// every secret the daemon happens to hold.
    ///
    /// Only needed for a custom `[agents]` preset whose CLI reads a variable the built-in set does
    /// not name, or to carry a gateway base-URL. Unused under `launcher` mode.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub forward_env: Vec<String>,
    /// `docker` mode: the DNS resolver ADDRESSES a contained job's `/etc/resolv.conf` names.
    /// Omitted ⇒ the host's own upstream resolvers are discovered and used; a host that names none
    /// refuses to run jobs rather than picking a public resolver nobody chose.
    ///
    /// This exists because docker's embedded resolver at `127.0.0.11` is unreachable from a gVisor
    /// sandbox — measured, with a runc control that succeeds on the identical image and network —
    /// and because `docker run --dns` does not change what the daemon writes into a container on a
    /// user-defined network. Addresses only, never hostnames: resolving the resolver is the problem
    /// being fixed. A loopback address is refused for the same reason `127.0.0.11` fails.
    ///
    /// Each address named here is opened by the job's egress policy on port 53 and nothing else,
    /// as a single host (`/32`, or `/128` for v6) — never a subnet.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dns_servers: Vec<String>,
    /// `docker` mode: the container runtime to run the job under (`docker run --runtime <name>`).
    /// Omitted ⇒ the daemon's default runtime (`runc`). The v1 sandbox posture sets this to `runsc`
    /// on Linux, where the default container shares the host kernel and gVisor is the primary
    /// boundary; a Mac seat leaves it unset and relies on the platform VM plus the hardening flags
    /// (`--cap-drop=ALL`, `--security-opt no-new-privileges`). The named runtime must be registered
    /// with the daemon (`docker info` → Runtimes); an unregistered name fails the run at spawn.
    /// Unused under `launcher` mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<String>,
    /// `docker` mode: the dedicated docker network a job's container joins (`docker run --network`).
    /// Omitted ⇒ the daemon default (the shared `bridge` network).
    ///
    /// **Setting this is what turns #797 egress containment on for this seat.** A job launched under
    /// it runs in a network namespace whose rules were installed before the job process existed, and
    /// a job whose containment cannot be established FAILS rather than running exposed. There is no
    /// second step: no root command, and nothing to reinstall after a reboot.
    ///
    /// Two reasons a *named* network rather than the default bridge:
    ///
    /// * **The seller's own services are not on it.** The rules deny by destination, and the seat's
    ///   LAN and host addresses fall inside those denies. A dedicated network keeps a job's traffic
    ///   off the bridge every other container on the box shares.
    /// * **DNS keeps working.** On a user-defined network a container resolves through docker's
    ///   embedded resolver at `127.0.0.11` inside its own netns, so no packet crosses to a host or LAN
    ///   resolver. On the shared default bridge docker copies the host's `resolv.conf` instead, and if
    ///   that names a LAN or host resolver then denying the LAN also denies DNS — which presents as
    ///   "the internet is broken" rather than as a firewall rule.
    ///
    /// See [`crate::sandbox_net`] for what the rules are and [`crate::sandbox_netns`] for how they are
    /// put in force.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<String>,
    /// `docker` mode: the TCP port range the per-job credential proxy (#647) binds inside, as
    /// `"<start>-<end>"` or a single `"<port>"`. Omitted ⇒ the shipped behaviour, an ephemeral port
    /// chosen by the kernel per job.
    ///
    /// This exists only so a static firewall rule can name the pinhole. The proxy's default bind is
    /// port 0 — a fresh random high port every job — and no `iptables` rule can express "whatever
    /// port the proxy happens to have got". Setting a range narrows the ports the proxy may use so
    /// the host deny can carry one matching exception; leaving it unset changes nothing about how
    /// the proxy binds today.
    ///
    /// The range must be at least as large as the number of jobs that can run concurrently: each
    /// contained job holds its own listener for its lifetime, and a range that runs out fails the
    /// job rather than falling back to a random port (the containment path has no fallbacks).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy_port_range: Option<String>,
    /// `docker` mode: credentials whose real value the #647 proxy sources from a FILE on the host
    /// rather than from the daemon's environment. Empty ⇒ no file-sourced credential, which is the
    /// shipped behaviour.
    ///
    /// The built-in [`crate::seller_exec::CONTAINED_CREDENTIALS`] table assumes the secret is already
    /// an environment variable the operator forwards. A harness that authenticates by browser login
    /// leaves its session in a file instead, so there is nothing to forward and the credential would
    /// cross into the container raw or not at all. Naming the file here lets the same
    /// placeholder-and-substitute mechanism cover it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub file_credentials: Vec<FileCredential>,
    /// `docker` mode: vendor-hosted MCP servers this seat offers to its jobs through the #647
    /// proxy — the Proxy swap route of the seller-tool onboarding
    /// (`docs/specs/seller-tool-onboarding/10-routing-and-options.md`). Empty ⇒ no such tool, which
    /// is the shipped behaviour.
    ///
    /// The vendor credential never enters the container. Per job the host reads it from the named
    /// file, mints a placeholder, registers the pair on the proxy, and hands the job an MCP server
    /// entry that carries only the placeholder and the proxy's address. See [`McpToolConfig`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mcp_tools: Vec<McpToolConfig>,
    /// `docker` mode: the vendor CLIs this seat holds logged in, each in its own persistent holder
    /// container, and offers to every job over a per-job Unix socket per tool — the Holder route of
    /// the seller-tool onboarding (`docs/specs/seller-tool-onboarding/10-routing-and-options.md`;
    /// the kit is `crates/maxplayer-tool-kit`). Empty ⇒ no held tool, the shipped behaviour.
    ///
    /// The credential and the vendor's login state live in the holder container, never in a job
    /// container. A job gets exactly two things from each holder: its own socket for that tool, and
    /// the operations the seller declared. Each entry's `server_name` is what the agent sees, and it
    /// must be unique across this list and `mcp_tools`. See [`HeldToolConfig`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub held_tools: Vec<HeldToolConfig>,
    /// `docker` mode: use a host Codex ChatGPT session through the per-job proxy.
    ///
    /// The auth file stays on the host. The container receives only per-job placeholders through the
    /// default gateway auth request. Absent means the existing API-key or harness auth behavior
    /// remains unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_chatgpt: Option<CodexChatgptConfig>,
    /// Docker-only harness session settings, independent of the authentication provider.
    #[serde(default, skip_serializing_if = "HarnessSessionSettings::is_empty")]
    pub harnesses: HarnessSessionSettings,
    /// `docker` mode: run the job's git delivery INSIDE the sandbox container (Track B).
    ///
    /// **The DEFAULT for a docker seat, since the container path was proven live.** Container
    /// delivery moves the clone, the completion gate, the commit and the push into ONE container, so
    /// the host never opens a git repository the job agent could write. The host then reads back only
    /// the commit oid and publishes it.
    ///
    /// Three states, and the absent one is what makes the default a default:
    ///
    /// * Absent under `docker` ⇒ **container delivery is ON** for a seat whose container runs as a
    ///   non-root uid. A docker seat that never named the key adopts the container path on upgrade.
    ///   A ROOT seat (daemon uid 0) resolves the absent key to the HOST path instead; see
    ///   [`Self::container_delivery_enabled`]. The seller boot line says which.
    /// * `Some(true)` under `docker` ⇒ ON, said out loud.
    /// * `Some(false)` under `docker` ⇒ the HOST path: the host clones the base, the container runs
    ///   the agent, and the host commits and pushes. This is the explicit opt-out, and it keeps
    ///   working.
    ///
    /// Under `launcher` mode there is no container to move the git steps into, so:
    ///
    /// * Absent ⇒ the host path, and no refusal. This is every launcher seat, and the flip of the
    ///   docker default must not make one of them refuse to boot.
    /// * `Some(true)` ⇒ REFUSED. The config says two different things about where git runs.
    /// * `Some(false)` ⇒ the host path, and no refusal: it names the path launcher mode already
    ///   takes, so it contradicts nothing.
    ///
    /// `Option<bool>` rather than `bool` for exactly one reason: `bool` cannot tell "the operator
    /// asked for the host path" apart from "the operator never wrote the key". The default may only
    /// move where a container exists, and that needs the difference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container_delivery: Option<bool>,
    /// `docker` mode, with container delivery on: how the container obtains the branch-scoped
    /// push token. Omitted ⇒ [`ContainerDeliveryToken::FreshAfterAgent`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container_delivery_token: Option<ContainerDeliveryToken>,
    /// `docker` mode, with `container_delivery_token = "long-lived"`: the relay's cap on a scoped
    /// token's lifetime, in seconds. The host REFUSES to mint a token whose `deadline + push margin`
    /// exceeds this cap, so a job that the relay would refuse at push time fails at launch instead.
    /// Omitted ⇒ [`crate::seller_exec::DEFAULT_CONTAINER_DELIVERY_TOKEN_CAP_SECS`] (6 hours, the
    /// relay brief's default). Must be greater than zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container_delivery_token_cap_secs: Option<u64>,
}

impl SandboxConfig {
    /// Whether this seat runs the job's git delivery inside the sandbox container.
    ///
    /// ONE place answers the question, because two places answered it differently and disagreed the
    /// moment the default moved. Reading `container_delivery` raw now gives the wrong answer for the
    /// commonest seat there is: a docker seat that never wrote the key.
    ///
    /// The mode is part of the answer, not a separate check. Launcher mode creates no container, so
    /// it is always the host path here; a `Some(true)` under launcher is refused by
    /// [`crate::seller_exec::SandboxPolicy::from_config`], which is where a config contradiction
    /// belongs.
    ///
    /// `container_uid` is the uid the container will run as — the daemon's own, what `docker run
    /// --user` gets. Under uid 0 the job is ROOT inside the container: it can unlink any file the
    /// delivery orchestrator shares with it, and the same-uid boundary between the two is at its
    /// weakest. Such a seat does not get the container path by default: the absent key resolves to
    /// the HOST path there, and only an explicit `container_delivery = true` selects the container
    /// (the operator chose it; the seller boot line still warns). A non-root uid keeps the docker
    /// default. Injected rather than read here so the resolution is testable for a root seat.
    pub fn container_delivery_enabled(&self, container_uid: u32) -> bool {
        matches!(self.mode, SandboxMode::Docker)
            && match self.container_delivery {
                Some(explicit) => explicit,
                None => container_uid != 0,
            }
    }
}

/// How a container-side delivery obtains its branch-scoped push token (`[sandbox]
/// container_delivery_token`).
///
/// The token is a NIP-98 `Authorization` header the host signs. It is scoped to the ONE delivery
/// ref, so a leaked token can push nothing but the seller's own delivery branch.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ContainerDeliveryToken {
    /// The host mints a FRESH 60-second token only after the container reports that the agent has
    /// exited and the delivery commit is gated. The container waits for the token file, reads it, and
    /// pushes. Works with a relay that enforces the standard ±60 s token age. The default.
    #[default]
    FreshAfterAgent,
    /// The host mints ONE token before the container starts, with a NIP-40 `expiration` of
    /// `deadline + push margin`. The container deletes the inputs file before the agent runs and
    /// pushes from memory at the end. Requires a relay that honours `expiration` for scoped tokens
    /// (relay Requirement B); refused at mint when the lifetime exceeds
    /// `container_delivery_token_cap_secs`.
    LongLived,
}

/// Host ChatGPT session source for a contained Docker Codex run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CodexChatgptConfig {
    /// Absolute path to the Codex `auth.json` file. The file is read before each run and is never
    /// mounted into the job container.
    pub auth_file: PathBuf,
}

/// One vendor-hosted MCP server a docker seat offers to its jobs through the credential proxy — the
/// Proxy swap route (`docs/specs/seller-tool-onboarding/10-routing-and-options.md`).
///
/// The job never holds the vendor credential. Per job the host reads the real value from
/// `credential`, mints a placeholder, and registers `(placeholder → real, upstream)` on the #647
/// proxy. The job's MCP client speaks to the proxy with the placeholder in its `Authorization:
/// Bearer` header; the proxy swaps the real value in at egress, only for this vendor's host, only
/// for the life of the job. A leaked placeholder is worthless: the vendor rejects it directly, and
/// the proxy forgets it when the job ends.
///
/// The proxy constrains the DESTINATION, not the operations. A credential the vendor scoped to the
/// job's resources (a read-only fine-grained token on one repository) is safe behind it; a broad
/// credential is not, and nothing here narrows it. Scope the credential at the vendor.
///
/// `deny_unknown_fields`, like every `[sandbox]` table: a misspelled key is a config error at boot,
/// not a tool that silently never appears.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpToolConfig {
    /// The MCP server name the agent sees (`mcpServers[].name`). ASCII letters, digits, `_` and
    /// `-` only; unique across the list. Checked in
    /// [`crate::seller_exec::SandboxPolicy::from_config`].
    pub name: String,
    /// The vendor's MCP endpoint, scheme and host included (e.g.
    /// `https://api.githubcopilot.com/mcp/`). Its scheme + authority is the ONE upstream the
    /// credential may be substituted for; its path is what the job's client posts to, through the
    /// proxy. `http://` is accepted for a test double on loopback and nothing else.
    pub url: String,
    /// Where the real credential lives on the host, and which JSON field holds it. The same two
    /// fields as [`FileCredential`], read by the same code, per job. The file is never mounted into
    /// the container.
    pub credential: CredentialFile,
    /// How the job's agent reaches the proxy. Omitted ⇒ [`McpToolTransport::Stdio`].
    #[serde(default)]
    pub transport: McpToolTransport,
}

/// One vendor CLI a docker seat holds logged in for its jobs — the Holder route
/// (`[[sandbox.held_tools]]`).
///
/// The seller daemon runs ONE holder container per entry for the daemon's whole life: `tool-holderd`
/// from `crates/maxplayer-tool-kit`, plus the vendor's own CLI, in an image the seller builds. The
/// holder enrols once at boot (or resumes the login it persisted in its state volume), then serves
/// the seller-declared operations to each job over that job's own Unix socket. A job's agent reaches
/// it through `tool-mcp-bridge`, baked into the sandbox image. Job end detaches the socket; the tool
/// stays enrolled. Daemon stop takes the tool away; nothing else does. Several entries mean several
/// holders, each with its own image, credential, login and volumes; a job gets one socket per tool,
/// mounted at `/run/holder/<server_name>`.
///
/// What never enters a job container: this credential file, the holder's state volume (the vendor
/// login), and the holder's runtime volume beyond the one `jobs/<job>` directory that holds the
/// job's socket. Every path here is a HOST path and is refused unless absolute, for the same reason
/// [`FileCredential::path`] gives.
///
/// Needs Docker Engine 26 or newer: the per-job socket reaches the job through a volume subpath
/// mount, which is what lets one long-lived holder serve jobs that did not exist when it started.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HeldToolConfig {
    /// The MCP server name the agent sees (`mcp__<server_name>__<operation>` in Claude Code). ASCII
    /// letters, digits, `_` and `-`; unique across `held_tools` and `mcp_tools`. It also names the
    /// holder container and its volumes, and the job's socket directory `/run/holder/<server_name>`.
    pub server_name: String,
    /// The holder image: `tool-holderd`, `holderctl` and the vendor CLI on `PATH`, built by the
    /// seller (`FROM` the kit image, or with its binaries copied in). The kit's own demo image
    /// (`crates/maxplayer-tool-kit/docker/Dockerfile`) is the reference.
    pub image: String,
    /// Host path to the seller-tool config JSON — the offering: the operations, their parameters,
    /// the vendor base URL. Mounted read-only into the holder. See
    /// `crates/maxplayer-tool-kit/templates/README.md`.
    pub config: PathBuf,
    /// Host path to the vendor credential the holder enrols with. Mounted read-only into the holder
    /// container ONLY; a job container never sees it.
    pub credential_file: PathBuf,
    /// Overrides the config JSON's `vendor_base_url` (e.g. to point a test seat at a fake vendor).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vendor_base_url: Option<String>,
    /// The vendor CLI inside the holder image, when it is not `vendor-cli` on `PATH`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vendor_cli: Option<String>,
    /// The docker network the holder joins, so it can reach the vendor. Omitted ⇒ the daemon
    /// default. The holder is the seller's trusted component; it is NOT egress-contained the way a
    /// job is, because it has to reach the vendor by design.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<String>,
    /// Refuse to boot when the holder cannot start or enrol, and refuse a job when it cannot be
    /// attached. Default false: the seat boots and logs the tool as unavailable, and a job runs
    /// without it — the same posture a vendor outage would give.
    #[serde(default)]
    pub required: bool,
}

/// A host file holding one credential in a top-level JSON string field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CredentialFile {
    /// ABSOLUTE host path. A relative path is refused rather than resolved, for the reason
    /// [`FileCredential::path`] gives.
    pub path: PathBuf,
    /// The top-level JSON field holding the credential (e.g. `token`). Only this field is read.
    pub field: String,
}

/// How a job's agent reaches a proxied vendor MCP server ([`McpToolConfig::transport`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum McpToolTransport {
    /// The agent spawns `mcp-http-bridge`, baked into the sandbox image, as a stdio MCP server. The
    /// bridge posts each JSON-RPC message to the proxy over HTTP with the placeholder as its bearer.
    /// Works with every ACP harness that supports a stdio MCP server, which is all of them. The
    /// default.
    #[default]
    Stdio,
    /// The agent's own Streamable-HTTP MCP client connects to the proxy URL directly, with the
    /// placeholder in an `Authorization` header the session config names. No bridge process.
    /// `claude-agent-acp` maps this ACP shape (source-checked on 0.85.0 and 0.104.1); a harness that does not map it
    /// gets no tool at all, so use this only where that is known.
    Http,
}

/// One credential the proxy reads from a host file (#852).
///
/// Every field is required and none is defaulted per-vendor: a wrong guess here sends a real
/// credential to a host nobody chose, and the operator already has to name the path and the field, so
/// naming the upstream and the redirect costs nothing extra.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileCredential {
    /// ABSOLUTE host path to the file the harness wrote (e.g.
    /// `/home/debian/.config/cursor/auth.json`).
    ///
    /// Absolute on purpose, and a relative path is refused rather than resolved: a daemon started by
    /// systemd need not share the operator's `$HOME`, so a path resolved against the wrong home would
    /// present as an auth failure inside the job rather than as a config error.
    pub path: PathBuf,
    /// The top-level JSON field holding the credential (e.g. `accessToken`).
    ///
    /// Only this field is ever read. A refresh token sitting beside it is neither read, forwarded, nor
    /// substituted — which is what bounds the exposure of a leaked placeholder to one job.
    pub field: String,
    /// The container environment variable that carries the PLACEHOLDER (e.g. `CURSOR_AUTH_TOKEN`).
    ///
    /// The real value never appears here; the proxy swaps it in at egress.
    pub env: String,
    /// The one upstream this credential may be substituted for (e.g. `https://api2.cursor.sh`).
    pub upstream: String,
    /// The client's own argument(s) for pointing it at a different API base (e.g. `--endpoint`). Each
    /// is emitted followed immediately by the proxy's URL.
    ///
    /// An ARGV flag rather than a base-URL environment variable because, measured on
    /// `cursor-agent 2026.07.09`, the env overrides are IGNORED for credential-bearing traffic: with
    /// `CURSOR_API_BASE_URL` and `CURSOR_API_ENDPOINT` both pointed at a local listener, the client
    /// still went to `api2.cursor.sh` and the listener received nothing. With this flag it received
    /// the request, credential verbatim in an `authorization` header. A vendor whose base URL *is*
    /// honoured through the environment belongs in `CONTAINED_CREDENTIALS` instead.
    ///
    /// **A list, because one flag is not always enough to contain one client.** A client may reach its
    /// API over more than one endpoint and redirect only the ones it was told about; the rest leave for
    /// the vendor and never reach the proxy at all. Measured on `cursor-agent 2026.08.11-e8db854`:
    /// `--endpoint` moves the control plane, and a separate undocumented `--agent-endpoint` moves the
    /// agent/inference leg.
    ///
    /// With only the first set, the control plane authenticates and the agent leg leaves for **its own
    /// host** — measured as `agentn.global.api5.cursor.sh`, which is not the `upstream` this credential
    /// names. On a contained seat that host is not in the egress policy, so the leg dies at name
    /// resolution (`getaddrinfo EAI_AGAIN`) without ever reaching authentication. Every job fails while
    /// the proxy log looks healthy, because nothing about that leg was ever addressed to the proxy.
    ///
    /// RETRACTED 2026-08-26 — the tree moved under this comment. It was written at `61ee4bc`
    /// (2026-08-24) and said naming both flags was "not sufficient", because the redirected agent leg
    /// reached the proxy and spoke h2c while [`crate::credential_proxy`] BUFFERED a request body this
    /// client never closes, so the request was never forwarded. `0769580` removed that buffering: the
    /// forward path now streams (`reqwest::Body::wrap_stream(size_bounded(idle_bounded(..)))`), and
    /// `58008b7` releases the response scrub per chunk rather than per idle. Both are ancestors here.
    ///
    /// So naming both flags IS the addressing fix, and a contained cursor seat is no longer blocked on
    /// this. `a086998` corrected the matching "unsupported" claims in the seller docs.
    ///
    /// ⚠ THE SIZE CAP DID NOT GO AWAY WITH THE BUFFER — it changed shape, and reading only the
    /// removal half of that diff says the opposite. `MAX_REQUEST_BODY_BYTES` is alive and still 32 MiB:
    /// a declared `content-length` over it is refused 413 BEFORE any forward, and the streamed body is
    /// bounded by `size_bounded` at the same constant. Two enforcement points, one number.
    ///
    /// Accepts a bare string (one flag) or a list. A bare string is taken **verbatim as a single
    /// flag** and is never split: an element containing whitespace is refused rather than shell-parsed,
    /// for the same reason [`deserialize_agent_command_argv`] refuses a shell string outright.
    #[serde(alias = "endpoint_arg", deserialize_with = "deserialize_endpoint_args")]
    pub endpoint_args: Vec<String>,
    /// Additional (flags, upstream) legs, for a client whose separate connections go to separate
    /// hosts. Measured on cursor-agent: `--endpoint` moves the control plane and `--agent-endpoint`
    /// moves the agent/inference leg, and the two legs' true destinations differ — one `upstream`
    /// cannot name both. Each leg gets its own proxy listener bound for that leg's authority, and
    /// the leg's flags are emitted pointing at that listener, so which base URL the client dials is
    /// what routes each leg to its true host — the client still cannot reach anything this list
    /// does not name.
    ///
    /// Optional and empty by default, so every existing config parses unchanged. NOTE FOR
    /// DOWNGRADES: a config that has adopted `legs` is refused by any binary predating this field
    /// (`deny_unknown_fields`), so rolling a seat back means restoring the pre-adoption config
    /// snapshot alongside the older binary — the binary alone is not a rollback.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub legs: Vec<CredentialLeg>,
}

/// One additional leg of a [`FileCredential`]: the client flag(s) that redirect this leg to the
/// proxy, and the true upstream this leg's traffic belongs to. Field semantics match the parent
/// credential's `endpoint_args`/`upstream` pair exactly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CredentialLeg {
    /// The client's argument(s) for pointing THIS leg at the proxy (e.g. `--agent-endpoint`). Same
    /// shape and refusals as [`FileCredential::endpoint_args`].
    #[serde(alias = "endpoint_arg", deserialize_with = "deserialize_endpoint_args")]
    pub endpoint_args: Vec<String>,
    /// The upstream base URL this leg's traffic is actually for (e.g.
    /// `https://agentn.global.api5.cursor.sh`).
    pub upstream: String,
}

impl SandboxConfig {
    /// The image the operator chose for docker jobs, `None` when the binary supplies its own
    /// version-pinned one (or no container is used). The `maxplayer` inside a chosen image is not
    /// updated with the host's.
    pub fn custom_image(&self) -> Option<&str> {
        match self.mode {
            SandboxMode::Docker => self.image.as_deref(),
            SandboxMode::Launcher => None,
        }
    }
}

/// Which executor the `[sandbox]` section selects.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SandboxMode {
    /// Prepend a launcher argv to the agent command (Phase-0 behavior; empty launcher = pass-through).
    #[default]
    Launcher,
    /// Run the agent command inside a container that mounts only the per-job workdir.
    Docker,
}

/// Persistent-seller-memory config (`[seller_memory]` section): the read-on-start +
/// retro-write-back knobs and the two plugin seams (prompt template paths). Every field has a
/// serde default so a config written before this section existed parses to the shipped defaults.
///
/// Placed top-level on `MaxplayerConfig` rather than nested under `[seller]`, so it needs no required
/// field on `SellerConfig`; the knobs and seams are identical either way.
///
/// This is **diagnostic/economic** context only. Nothing here ever feeds the pay gate, the
/// journal, or the receipt bind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SellerMemoryConfig {
    /// Inline the distilled `MEMORY.md` index into the agent's job prompt at start. Default
    /// **on**; when **false** the composed prompt is byte-identical to the memory-off output.
    #[serde(default = "default_memory_enabled")]
    pub memory_enabled: bool,
    /// Run one best-effort retro agent turn after a delivered-**paid** job to update memory.
    /// Default **on**; gated separately from `memory_enabled` (the read path is cheap, the retro
    /// turn costs a model call). Never blocks or affects the money path.
    #[serde(default = "default_retro_enabled")]
    pub retro_enabled: bool,
    /// Plugin seam: template for the retro/distiller prompt. Unset ⇒ the in-repo default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retro_prompt_path: Option<PathBuf>,
    /// Plugin seam: template framing how `MEMORY.md` is inlined at job start. Unset ⇒ in-repo
    /// default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_on_start_template_path: Option<PathBuf>,
}

impl Default for SellerMemoryConfig {
    fn default() -> Self {
        Self {
            memory_enabled: default_memory_enabled(),
            retro_enabled: default_retro_enabled(),
            retro_prompt_path: None,
            read_on_start_template_path: None,
        }
    }
}

/// Seller lifecycle **announce** config (`[seller_announce]` section). Wires the daemon's
/// structured lifecycle events (online/claimed/delivered/collected/refused/reconcile-released/
/// job-failed) to a pluggable external sink command that receives one JSON event on stdin.
///
/// NOTE (same build judgment call as [`SellerMemoryConfig`]): the natural spelling would nest
/// this under `[seller]`, but `SellerConfig`'s literal is constructed in `seller.rs` — a money-
/// path file the gateway build must not touch. Placing it top-level as `[seller_announce]` on
/// `MaxplayerConfig` (built only via `Default`) delivers the identical knob without touching any
/// money file. Cosmetic nesting only; behavior is unchanged.
///
/// **Feature OFF by default**: an absent section (or an empty `command`) means the daemon emits
/// nothing and spawns no process — byte-identical behavior to before the feature existed. This is
/// diagnostic/observability context only; nothing here ever feeds the pay gate, journal, or
/// receipt bind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SellerAnnounceConfig {
    /// Sink command as an argv array (no-shell by construction, like `agent_command`). Empty ⇒
    /// feature OFF. Each lifecycle event spawns this command with the event JSON on stdin.
    #[serde(default)]
    pub command: Vec<String>,
    /// Upper bound (ms) the daemon waits for one sink invocation before killing it. Emission is
    /// always off the event loop (its own detached thread), so this bounds only that thread — the
    /// seller loop is never blocked regardless. Default **2000**.
    #[serde(default = "default_announce_timeout_ms")]
    pub timeout_ms: u64,
}

impl Default for SellerAnnounceConfig {
    fn default() -> Self {
        Self {
            command: Vec::new(),
            timeout_ms: default_announce_timeout_ms(),
        }
    }
}

impl SellerAnnounceConfig {
    /// True when every field is at its shipped default (so config.toml stays clean — the section
    /// only serializes once an operator sets a sink command or a non-default bound).
    fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// True when a sink command is configured (feature ON).
    pub fn is_enabled(&self) -> bool {
        !self.command.is_empty()
    }
}

/// serde default for [`SellerAnnounceConfig::timeout_ms`] — a 2s bound on one sink invocation.
pub fn default_announce_timeout_ms() -> u64 {
    2000
}

/// Seller **brain/episode telemetry** config (`[telemetry]` section). Wires every captured
/// [`Episode`](crate::episode::Episode) — the per-job reasoning + economics record already written
/// to `episodes.jsonl` — to a live stream so an operator can watch what is going on inside a
/// maxplayer's brain: a pluggable sink command (one JSON event on stdin, same exec/timeout contract as
/// [`SellerAnnounceConfig`]) and/or an append-only JSONL mirror file. See [`crate::telemetry`].
///
/// **Feature ON by default** (`enabled = true`): the channel is armed. It only produces output
/// once a `command` and/or `mirror_file` is configured — with both unset, `enabled` alone emits
/// nowhere (and `episodes.jsonl` is unaffected either way). This is deliberate: telemetry is the
/// live wire over the top of the on-disk episode log, not a second copy of it — so the default
/// does not silently duplicate `episodes.jsonl` to a new file.
///
/// NOTE (same money-path build boundary as [`SellerMemoryConfig`] / [`SellerAnnounceConfig`]):
/// top-level on `MaxplayerConfig` (built only via `Default`) so no money-path file is touched.
///
/// Diagnostic/observability only, sharing the episode's guarantees: an event NEVER carries a
/// token/key/proof-secret (it wraps an `Episode`, which holds none — see `episode.rs`), emission is
/// best-effort off the hot path, and a sink/mirror failure never blocks or loses the
/// `episodes.jsonl` append (the caller performs that FIRST). Nothing here ever feeds the pay gate,
/// journal, or receipt bind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TelemetryConfig {
    /// Arm the telemetry channel. Default **true**. When false, no event is emitted or mirrored
    /// (episodes.jsonl is unaffected).
    #[serde(default = "default_telemetry_enabled")]
    pub enabled: bool,
    /// Sink command as an argv array (no-shell by construction, like `agent_command`). Empty ⇒ no
    /// sink process is spawned. Each episode spawns this command with the event JSON on stdin.
    #[serde(default)]
    pub command: Vec<String>,
    /// Upper bound (ms) the emitter waits for one sink invocation before killing it. Emission is
    /// off the hot path (its own detached thread), so this bounds only that thread — the seller
    /// loop and the episode append are never blocked regardless. Default **2000**.
    #[serde(default = "default_telemetry_timeout_ms")]
    pub timeout_ms: u64,
    /// Optional append-only JSONL mirror path. Unset ⇒ no mirror. When set, each event is durably
    /// appended to this file in addition to (or instead of) the sink command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mirror_file: Option<PathBuf>,
}

impl Default for TelemetryConfig {
    fn default() -> Self {
        Self {
            enabled: default_telemetry_enabled(),
            command: Vec::new(),
            timeout_ms: default_telemetry_timeout_ms(),
            mirror_file: None,
        }
    }
}

impl TelemetryConfig {
    /// True when every field is at its shipped default (so config.toml stays clean — the section
    /// only serializes once an operator points it somewhere or changes the bound/enablement).
    fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// True when the channel is armed AND has somewhere to emit (a sink command or a mirror file).
    /// `enabled` alone (no command, no mirror) is armed-but-unpointed and emits nowhere.
    pub fn is_active(&self) -> bool {
        self.enabled && (!self.command.is_empty() || self.mirror_file.is_some())
    }
}

/// serde default for [`TelemetryConfig::enabled`] — the brain-telemetry channel is ON by default.
pub fn default_telemetry_enabled() -> bool {
    true
}

/// serde default for [`TelemetryConfig::timeout_ms`] — a 2s bound on one sink invocation.
pub fn default_telemetry_timeout_ms() -> u64 {
    2000
}

/// `[buyer_reservation_floor]` — release a reservation nothing ever tried to pay, on the buyer's
/// own clock.
///
/// **Feature OFF by default.** Today a dead reservation is freed only when the relay stops
/// answering for its job, so the buyer's release of its own funds is gated on a third party's
/// retention policy. `reservations.created_at_unix` is the one clock that cannot become
/// unreachable: local, written at award, immutable.
///
/// The floor is deliberately narrow. It applies ONLY where the payment journal shows that nothing
/// was ever attempted ([`crate::buyer::lifecycle::PaymentProgress::None`]) — never to a debt that
/// was attempted and refused, which looks identical in the reservation row and is genuinely owed.
///
/// Enabling this is a money decision, not a tuning knob: a released reserve can fund a new award
/// while the old row later converts `Released → Spent`, so an over-eager floor spends past the
/// intended ceiling rather than losing funds outright. It ships off, and it stays off until
/// someone decides the grace is right for their deployment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BuyerReservationFloorConfig {
    /// Release unattempted reservations past the grace. Default **false**.
    #[serde(default)]
    pub enabled: bool,
    /// Seconds past a reservation's creation before the floor may release it. Default **21600**
    /// (6h) — comfortably beyond the 3600 s default job deadline plus reconcile cadence, so a job
    /// still inside its own lifetime is never a candidate.
    #[serde(default = "default_reservation_floor_grace_secs")]
    pub grace_secs: u64,
}

impl Default for BuyerReservationFloorConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            grace_secs: default_reservation_floor_grace_secs(),
        }
    }
}

impl BuyerReservationFloorConfig {
    /// True when every field is at its shipped default, so `config.toml` stays clean.
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// serde default for [`BuyerReservationFloorConfig::grace_secs`] — 6 hours.
pub fn default_reservation_floor_grace_secs() -> u64 {
    21_600
}

/// `[seller_heartbeat]` — cadence + enablement for the addressable kind-30340 liveness event.
/// **Feature ON by default**: a running seller advertises liveness every
/// [`interval_secs`](SellerHeartbeatConfig::interval_secs) seconds. The heartbeat is
/// diagnostic/discovery context only — publish failures log-and-continue and it never blocks the
/// job loop, feeds the pay gate, or binds a receipt. Tests can override the cadence/enablement
/// via [`crate::heartbeat::HEARTBEAT_INTERVAL_ENV`] / [`crate::heartbeat::HEARTBEAT_ENABLED_ENV`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SellerHeartbeatConfig {
    /// Publish heartbeats while the daemon runs. Default **true**.
    #[serde(default = "default_heartbeat_enabled")]
    pub enabled: bool,
    /// Cadence in seconds. Default **300** (~5 min). A swarm seat keeps it at 300 or below: a swarm
    /// buyer treats a seat whose newest beat is over 15 minutes old as offline and sends it nothing
    /// (the beat does not state its cadence).
    #[serde(default = "default_heartbeat_interval_secs")]
    pub interval_secs: u64,
    /// Relay-stall watchdog threshold, in **missed heartbeat intervals**. Default **3**. When no
    /// own heartbeat has round-tripped on the live subscription for this many intervals, the daemon
    /// treats the subscription as silently dead and reconnects + resubscribes (issue #142). The
    /// watchdog rides the heartbeat mechanism, so it is inert when `enabled` is false.
    #[serde(default = "default_heartbeat_stall_missed_intervals")]
    pub stall_missed_intervals: u32,
}

impl Default for SellerHeartbeatConfig {
    fn default() -> Self {
        Self {
            enabled: default_heartbeat_enabled(),
            interval_secs: default_heartbeat_interval_secs(),
            stall_missed_intervals: default_heartbeat_stall_missed_intervals(),
        }
    }
}

impl SellerHeartbeatConfig {
    /// True when every field is at its shipped default (so config.toml stays clean — the section
    /// only serializes once an operator sets a non-default knob).
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// serde default for [`SellerHeartbeatConfig::enabled`] — heartbeats ON.
pub fn default_heartbeat_enabled() -> bool {
    true
}

/// serde default for [`SellerHeartbeatConfig::interval_secs`] — 300s (~5 min).
pub fn default_heartbeat_interval_secs() -> u64 {
    300
}

/// serde default for [`SellerHeartbeatConfig::stall_missed_intervals`] — 3 missed intervals.
pub fn default_heartbeat_stall_missed_intervals() -> u32 {
    3
}

/// Boot-time push-preflight config (`[seller_preflight]` section). Gates the seller daemon's
/// one-shot WRITE-auth probe at startup (a `git push --dry-run` against the seller's relay-git
/// canonical repo) so environment breakage — most notably git < 2.54 silently dropping the
/// Authorization credential on the git-receive-pack POST (reads work, pushes 401) — surfaces at
/// BOOT instead of mid-job.
///
/// NOTE (same money-path build boundary as [`SellerMemoryConfig`] / [`SellerAnnounceConfig`]): the
/// natural spelling would nest this under `[seller]`, but `SellerConfig`'s literal is constructed
/// in `seller.rs` — a money-path file this change must not touch. A new required field there would
/// force editing that literal. Placing it top-level as `[seller_preflight]` on `MaxplayerConfig` (built
/// only via `Default`) delivers the identical knob without touching any money file. Cosmetic only;
/// the probe is diagnostic — it NEVER feeds the pay gate, journal, or receipt bind, and NEVER
/// refuses boot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SellerPreflightConfig {
    /// Run the boot-time dry-run push probe. Default **true**. Set false (or the env override
    /// `MAXPLAYER_SELLER_BOOT_PUSH_PREFLIGHT=0`) to skip — e.g. tests, or air-gapped first boots.
    #[serde(default = "default_boot_push_preflight")]
    pub boot_push_preflight: bool,
}

impl Default for SellerPreflightConfig {
    fn default() -> Self {
        Self {
            boot_push_preflight: default_boot_push_preflight(),
        }
    }
}

impl SellerPreflightConfig {
    /// True when every field is at its shipped default (so config.toml stays clean — the section is
    /// only serialized once an operator sets a non-default knob).
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// serde default for [`SellerPreflightConfig::boot_push_preflight`] — probe ON.
pub fn default_boot_push_preflight() -> bool {
    true
}

/// `[platform_fee]` — the ONE operational switch on the seller node's automatic platform fee
/// remittance (seller fee stage 2a, addendum 1). Top-level rather than inside `[seller]` for the
/// same structural reason as [`SellerPreflightConfig`]: a serde default on a nested table reaches
/// every existing `config.toml` without a rewrite.
///
/// ## What this is
///
/// An **operational safety valve**. Money leaves the seller's wallet with no human in the loop once
/// a payment is collected (see `seller_node::run` and `fee_remit`), so an operator needs a way to
/// stop those outbound payments without patching a binary — a mint that is misbehaving, a payout
/// host that is down, an incident. `auto_remit = false` (or `MAXPLAYER_PLATFORM_FEE__AUTO_REMIT=false`)
/// does exactly one thing: the node stops ATTEMPTING a remittance — on BOTH of its paths, the
/// collect path's attempt and the run loop's retry tick (stage 2a, addendum 2). One flag, both paths.
///
/// ## What this is NOT
///
/// - **Not an authorization boundary.** The fee is owed whether or not this is on; the switch does not
///   forgive it. Accrual is untouched: every collected payment still journals its platform fee, the
///   unremitted balance keeps growing and stays visible in `maxplayer seller fees`, and the next
///   remittance — automatic once the switch is back on, or `maxplayer seller fees remit --confirm`
///   run by hand — pays the whole accumulated balance.
/// - **Not a way to change where or how much.** It cannot touch the destination
///   ([`crate::platform_fee::PLATFORM_FEE_ADDRESS`]) or the rate
///   ([`crate::platform_fee::PLATFORM_FEE_BPS`]); both are compiled in, and this table
///   (`deny_unknown_fields`) has no key for either.
/// - **Not a gate on the manual command.** `maxplayer seller fees remit --confirm` is the operator's
///   recovery path and pays regardless of this switch; the switch governs the automatic attempt only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlatformFeeConfig {
    /// Attempt to remit the accrued platform fee automatically — after each collected payment, and
    /// on the node's retry tick while a remittance is failing. Default **true**. Set false (or the
    /// env override `MAXPLAYER_PLATFORM_FEE__AUTO_REMIT=false`) to stop both automatic attempts; the
    /// fee keeps accruing and the balance stays owed and visible.
    #[serde(default = "default_auto_remit")]
    pub auto_remit: bool,
}

impl Default for PlatformFeeConfig {
    fn default() -> Self {
        Self {
            auto_remit: default_auto_remit(),
        }
    }
}

impl PlatformFeeConfig {
    /// True when every field is at its shipped default (so config.toml stays clean — the section is
    /// only serialized once an operator sets a non-default knob).
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// serde default for [`PlatformFeeConfig::auto_remit`] — automatic remittance ON.
pub fn default_auto_remit() -> bool {
    true
}

impl SellerMemoryConfig {
    /// True when every field is at its shipped default (so config.toml stays clean — the section
    /// is only serialized once an operator sets a non-default knob).
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// serde default for [`SellerMemoryConfig::memory_enabled`] — read-on-start ON.
pub fn default_memory_enabled() -> bool {
    true
}

/// serde default for [`SellerMemoryConfig::retro_enabled`] — retro write-back ON.
pub fn default_retro_enabled() -> bool {
    true
}

/// Default for [`SellerConfig::contribution_enabled`] — contribution support ON.
pub fn default_contribution_enabled() -> bool {
    true
}

/// serde default for [`SellerConfig::slots`]: 3 (issue #378). A `[seller]` block that does not set
/// `slots` runs three concurrent execution slots. (Per-entry `AgentSlotConfig.slots` was removed as
/// dead weight; this homogeneous top-level count is the only concurrency knob.)
pub fn default_slots() -> usize {
    3
}

/// serde default for [`SellerConfig::offer_backfill_secs`]: 1200s (20 min). A `[seller]` block
/// written before this field existed parses to this default; `0` must be set explicitly.
pub fn default_offer_backfill_secs() -> u64 {
    1200
}

/// Per-seller NIP-34 `d` / path leaf. Relay `.names/` registry is GLOBAL across
/// owners — a shared constant like `maxplayer-seller` collides and seeds fail silently.
pub fn default_relay_git_repo_id(seller_pubkey_hex: &str) -> String {
    let pk = seller_pubkey_hex.trim().to_ascii_lowercase();
    let short = &pk[..16.min(pk.len())];
    format!("m{short}")
}

/// Build the default relay-git remote for a seller pubkey (self-owned namespace).
pub fn default_relay_git_remote(seller_pubkey_hex: &str) -> String {
    let pk = seller_pubkey_hex.trim().to_ascii_lowercase();
    let repo = default_relay_git_repo_id(&pk);
    format!("{DEFAULT_RELAY_GIT_BASE}/{pk}/{repo}.git")
}

/// Repo `d`-tag / path leaf for a relay-git remote (`…/git/<owner>/<repo>[.git]`).
pub fn relay_git_repo_id(remote_url: &str) -> Option<String> {
    let lower = remote_url.trim().to_ascii_lowercase();
    let idx = lower.find("/git/")?;
    let prefix_len = "/git/".len();
    let rest = remote_url.trim().get(idx + prefix_len..)?;
    let mut parts = rest.split('/').filter(|p| !p.is_empty());
    let _owner = parts.next()?;
    let mut repo = parts.next()?.to_owned();
    if let Some(stripped) = repo.strip_suffix(".git") {
        repo = stripped.to_owned();
    }
    if repo.is_empty() || parts.next().is_some() {
        return None;
    }
    Some(repo)
}

/// Endpoint-redirect flags: a bare string is ONE flag, a list is several.
///
/// Deliberately more permissive than [`deserialize_agent_command_argv`], and the difference is not an
/// inconsistency. There, a string is refused because a whole argv given as a string can only mean
/// "split this on spaces for me". Here a string is unambiguous — it is one flag — so accepting it
/// keeps every `endpoint_arg = "--endpoint"` config working untouched. What is refused is the case
/// where those two meanings collide: an element containing whitespace, which is a shell line wearing a
/// flag's clothes. It is rejected rather than split, so no config can smuggle argv through this seam.
fn deserialize_endpoint_args<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::{self, SeqAccess, Visitor};
    use std::fmt;

    fn check(flag: String) -> Result<String, String> {
        if flag.trim().is_empty() {
            return Err("endpoint flag must not be empty".into());
        }
        // ANY whitespace, not "more than one whitespace-separated word". `split_whitespace().count()`
        // reads as a check for shell strings and is not one: `" --endpoint "` and `"\t--endpoint"` both
        // yield exactly one word and would pass, then be emitted as an argv element with the padding
        // still attached — an element the client sees as a different flag than the one written.
        if flag.chars().any(char::is_whitespace) {
            return Err(format!(
                "endpoint flag {flag:?} contains whitespace; give one flag per list entry, with no \
                 padding, rather than a shell string"
            ));
        }
        Ok(flag)
    }

    struct EndpointArgsVisitor;

    impl<'de> Visitor<'de> for EndpointArgsVisitor {
        type Value = Vec<String>;

        fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
            formatter.write_str("an endpoint flag, or a list of them")
        }

        fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
            Ok(vec![check(value.to_owned()).map_err(E::custom)?])
        }

        fn visit_string<E: de::Error>(self, value: String) -> Result<Self::Value, E> {
            Ok(vec![check(value).map_err(E::custom)?])
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut out = Vec::new();
            while let Some(item) = seq.next_element::<String>()? {
                out.push(check(item).map_err(de::Error::custom)?);
            }
            if out.is_empty() {
                return Err(de::Error::custom(
                    "endpoint_args must name at least one flag; an empty list would leave the \
                     client talking to the vendor with the placeholder",
                ));
            }
            Ok(out)
        }
    }

    deserializer.deserialize_any(EndpointArgsVisitor)
}

fn deserialize_optional_agent_argv<'de, D>(deserializer: D) -> Result<Option<Vec<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    deserialize_agent_command_argv(deserializer).map(Some)
}

fn deserialize_agent_command_argv<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::{self, SeqAccess, Visitor};
    use std::fmt;

    struct ArgvVisitor;

    impl<'de> Visitor<'de> for ArgvVisitor {
        type Value = Vec<String>;

        fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
            formatter.write_str("argv array (not a shell string)")
        }

        fn visit_str<E: de::Error>(self, _value: &str) -> Result<Self::Value, E> {
            Err(E::custom(
                "argv must be an array, not a string/shell value",
            ))
        }

        fn visit_string<E: de::Error>(self, value: String) -> Result<Self::Value, E> {
            self.visit_str(&value)
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut out = Vec::new();
            while let Some(item) = seq.next_element::<String>()? {
                out.push(item);
            }
            if out.is_empty() {
                return Err(de::Error::custom("argv must be non-empty"));
            }
            Ok(out)
        }
    }

    deserializer.deserialize_any(ArgvVisitor)
}

/// One custom agent preset. Exactly one of two forms (docs/specs/hook-agents.md §2):
///
/// - `[agents.<name>] argv = [...]` — a launch command for the seller ACP driver, run in our
///   sandbox, same no-shell argv-array rule as `agent_command`.
/// - `[agents.<name>] hook = [...]` — the seller's OWN agent behind a command the daemon runs once
///   per turn (the hook contract). It serves inline, non-contribution jobs only. `family`/`model`
///   are optional SELF-REPORTED filter values for a hook; refused on an `argv` preset, whose
///   harness reports its own model.
///
/// The one-of rule is checked by [`AgentPresetConfig::validate`] at config load.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentPresetConfig {
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "deserialize_agent_command_argv"
    )]
    pub argv: Vec<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_optional_agent_argv"
    )]
    pub hook: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub family: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

impl AgentPresetConfig {
    /// An ACP preset from its argv (the historical form).
    pub fn acp(argv: Vec<String>) -> Self {
        Self {
            argv,
            ..Self::default()
        }
    }

    /// A hook preset from its argv.
    pub fn hook(argv: Vec<String>) -> Self {
        Self {
            hook: Some(argv),
            ..Self::default()
        }
    }

    /// Whether this preset is a hook (the seller's own agent behind a command).
    pub fn is_hook(&self) -> bool {
        self.hook.is_some()
    }

    /// The one-of rule and the self-report rules, for preset `name`.
    pub fn validate(&self, name: &str) -> Result<(), String> {
        match (self.argv.is_empty(), &self.hook) {
            (false, Some(_)) => {
                return Err(format!(
                    "[agents.{name}]: set exactly one of `argv` (an ACP harness) or `hook` (your own agent), not both"
                ));
            }
            (true, None) => {
                return Err(format!(
                    "[agents.{name}]: set `argv` (an ACP harness) or `hook` (your own agent)"
                ));
            }
            _ => {}
        }
        if !self.is_hook() && (self.family.is_some() || self.model.is_some()) {
            return Err(format!(
                "[agents.{name}]: `family`/`model` apply to a `hook` preset only (an ACP harness reports its own model)"
            ));
        }
        if let Some(family) = self.family.as_deref() {
            if !crate::agent_presets::HARNESS_FAMILIES.contains(&family) {
                return Err(format!(
                    "[agents.{name}]: unknown family {family:?} (want one of {})",
                    crate::agent_presets::HARNESS_FAMILIES.join("|")
                ));
            }
            if let Some(derived) = crate::agent_presets::builtin_family_for_name(name) {
                if derived != family {
                    return Err(format!(
                        "[agents.{name}]: family {family:?} contradicts the built-in name {name:?} (family {derived:?})"
                    ));
                }
            }
        }
        if let Some(model) = self.model.as_deref() {
            if model.trim().is_empty() {
                return Err(format!("[agents.{name}]: `model` must not be empty"));
            }
            if self.family.is_none() && crate::agent_presets::builtin_family_for_name(name).is_none() {
                return Err(format!(
                    "[agents.{name}]: `model` needs `family` (a model is advertised per harness family)"
                ));
            }
        }
        Ok(())
    }
}

/// `[buyer]` new-award policy and hop planner knobs.
///
/// The fee-buffer multiplier is applied at hop **plan time** to the record's authorized cost
/// (quoted cost + multiplier × the source mint's own melt fee reserve). Recovery still compares
/// a replacement quote against that recorded ceiling unchanged — the tolerance lives in the
/// record, not in the comparison (issue #760). Default **2**. **0** restores exact quoted-cost
/// authorization.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BuyerConfig {
    /// Seller public identities excluded from NEW awards, including this buyer's own seller.
    /// Canonical lowercase 64-character hex; existing awards/recovery remain binding.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "deserialize_blocked_sellers"
    )]
    pub blocked_sellers: Vec<String>,
    /// Multiplier on the source mint's melt fee reserve, added to the hop record's authorized
    /// cost at plan time. Default **2**. **0** restores exact quoted-cost authorization.
    #[serde(default = "default_hop_fee_buffer_multiplier")]
    pub hop_fee_buffer_multiplier: u64,
}

impl Default for BuyerConfig {
    fn default() -> Self {
        Self {
            blocked_sellers: Vec::new(),
            hop_fee_buffer_multiplier: default_hop_fee_buffer_multiplier(),
        }
    }
}

impl BuyerConfig {
    /// True when every field is at its shipped default (so config.toml stays clean — the section
    /// only serializes once an operator sets a non-default knob).
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// Validate at deserialization so both file and environment config layers fail closed.
fn deserialize_blocked_sellers<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<String>, D::Error> {
    let sellers = Vec::<String>::deserialize(deserializer)?;
    for (index, seller) in sellers.iter().enumerate() {
        let valid = buyer_pubkey_is_wire_shaped(seller);
        #[cfg(feature = "gateway")]
        let valid = valid && buyer_pubkey_is_reachable(seller);
        if !valid {
            return Err(serde::de::Error::custom(format!(
                "buyer.blocked_sellers[{index}] must be a seller public key in canonical lowercase 64-character hex (not a name, npub, or secret key)"
            )));
        }
    }
    Ok(sellers)
}

/// serde default for [`BuyerConfig::hop_fee_buffer_multiplier`] — 2× the mint's melt fee reserve.
pub fn default_hop_fee_buffer_multiplier() -> u64 {
    2
}

/// Available without gateway dependencies so offline configuration tools load the same
/// defaults. The private-content default-loading regression checks this against the
/// shared wire protocol's service identity.
pub const DEFAULT_PRIVACY_SERVICE_PUBKEY: &str =
    "31b18b42bcef9842c10e518834d32da2a0f8f6f8f3758124e25cc392ada1fe5c";

/// Private-job defaults and deployment-owned content recipient/hosting policy.
/// These are read at startup like the rest of the home config. No private keys are stored here.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct PrivacyConfig {
    pub private_content_v2: bool,
    pub private_job_repos: bool,
    pub private_jobs: bool,
    pub default_visibility: String,
    pub service_pubkey: Option<String>,
    pub git_base: Option<String>,
}
impl Default for PrivacyConfig {
    fn default() -> Self {
        Self {
            private_content_v2: true,
            private_job_repos: true,
            private_jobs: true,
            default_visibility: "private".into(),
            service_pubkey: Some(DEFAULT_PRIVACY_SERVICE_PUBKEY.into()),
            git_base: Some(format!("{DEFAULT_RELAY_GIT_BASE}/")),
        }
    }
}
impl PrivacyConfig {
    pub fn is_default(&self) -> bool {
        self == &Self::default()
    }
}

/// Default parked-session lifetime (`docs/specs/session-jobs.md` §0 item 5): 6 h.
pub const DEFAULT_SESSION_LIFETIME_SECS: u64 = 21_600;
/// Default parked-session disk budget per seat (§0 item 12): 20 GiB, for a seat whose operator set
/// `[sessions] enabled = true`.
pub const DEFAULT_SESSION_DISK_BUDGET_BYTES: u64 = 20 * 1024 * 1024 * 1024;
/// Default parked-session disk budget for a seat that has sessions on only because `enabled` is
/// unset (the default): 5 GiB, so a seat that never chose sessions does not give them 20 GiB.
pub const DEFAULT_SESSION_DISK_BUDGET_BYTES_UNSET: u64 = 5 * 1024 * 1024 * 1024;
/// Default wrap-up margin before a turn's deadline (§4): 300 s, unmeasured.
pub const DEFAULT_SESSION_WRAP_UP_SECS: u64 = 300;
/// Default per-session cap multiplier when no `max_session_sats` is given (§0 item 12).
pub const DEFAULT_SESSION_CAP_MULTIPLIER: u64 = 10;

/// `[sessions]` — session (multi-turn) jobs, both roles. ON by default: `enabled` unset reads as on
/// ([`SessionsConfig::enabled`]). With `enabled = false` no claim carries `["session","1"]`, no
/// follow-up is sent or accepted, and every code path and every wire byte is the pre-session one.
/// Whether the operator SET `enabled = true` ([`SessionsConfig::explicitly_enabled`]) still matters
/// on a seller: only then does a runsc seat that cannot keep a session FAIL `maxplayer doctor`
/// (unset: WARN, single-turn jobs continue), and only then is the disk budget 20 GiB (unset:
/// 5 GiB). Absent from a written config while it equals the default, so an existing `config.toml`
/// round-trips unchanged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SessionsConfig {
    /// `None` (unset) = on. Read it through [`SessionsConfig::enabled`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// Seller: a parked session idle this long is expired by the GC pass.
    pub lifetime_secs: u64,
    /// Seller: sum of parked sessions' measured size; oldest evicted first when exceeded. `None`
    /// (unset) resolves through [`SessionsConfig::disk_budget`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disk_budget_bytes: Option<u64>,
    /// Seller: `session/cancel` is sent at `deadline - wrap_up_secs`.
    pub wrap_up_secs: u64,
    /// Buyer: default session cap; `None` => `10 x` the job price.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_cap_sats: Option<u64>,
}
impl Default for SessionsConfig {
    fn default() -> Self {
        Self {
            enabled: None,
            lifetime_secs: DEFAULT_SESSION_LIFETIME_SECS,
            disk_budget_bytes: None,
            wrap_up_secs: DEFAULT_SESSION_WRAP_UP_SECS,
            session_cap_sats: None,
        }
    }
}
impl SessionsConfig {
    pub fn is_default(&self) -> bool {
        self == &Self::default()
    }
    /// Whether session jobs are on for this home (both roles): unset reads as on.
    pub fn enabled(&self) -> bool {
        self.enabled.unwrap_or(true)
    }
    /// Whether the operator wrote `enabled = true`, as opposed to inheriting the default.
    pub fn explicitly_enabled(&self) -> bool {
        self.enabled == Some(true)
    }
    /// Seller parked-session disk budget: an explicit `disk_budget_bytes` wins; otherwise 20 GiB
    /// when the operator set `enabled = true`, and 5 GiB when sessions are on only by default.
    pub fn disk_budget(&self) -> u64 {
        self.disk_budget_bytes
            .unwrap_or(if self.explicitly_enabled() {
                DEFAULT_SESSION_DISK_BUDGET_BYTES
            } else {
                DEFAULT_SESSION_DISK_BUDGET_BYTES_UNSET
            })
    }
    /// The session cap for a job priced `price_sats`: explicit > config > `10 x price`.
    pub fn cap_for(&self, explicit: Option<u64>, price_sats: u64) -> u64 {
        explicit
            .or(self.session_cap_sats)
            .unwrap_or_else(|| price_sats.saturating_mul(DEFAULT_SESSION_CAP_MULTIPLIER))
    }
}

/// `[swarm]` — the buyer daemon's swarm engine (docs/specs/swarm.md §7, §8). OFF by default: with
/// `enabled = false` no engine task starts, no `swarm_*` MCP tool is listed and the daemon answers a
/// `swarm_*` call exactly as it answers any unknown method. Absent from a written config while it
/// equals the default, so an existing `config.toml` round-trips unchanged.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SwarmConfig {
    pub enabled: bool,
}
impl SwarmConfig {
    pub fn is_default(&self) -> bool {
        self == &Self::default()
    }
}

/// `[reports] auto` — how `maxplayer report` (and the MCP `report` tool) asks before it sends a bug
/// report to the maxplayer team (docs/specs/maxplayer-report.md §5).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReportsAuto {
    /// Every report shows its full payload and waits for the user's yes (the default).
    #[default]
    Ask,
    /// A report made only of error-ring entries (no summary written by the agent, no job content)
    /// is sent without asking; anything else still asks.
    Always,
    /// No report is sent, and agents get no "you can offer a report" hints.
    Never,
}

/// `[reports]` — bug reports to the maxplayer team (docs/specs/maxplayer-report.md §5). Defaults
/// (`auto = "ask"`, `send_on_error = false`) when absent; never written while default, so an existing
/// `config.toml` round-trips unchanged.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ReportsConfig {
    pub auto: ReportsAuto,
    /// Spec §12.1: the seller daemon (`maxplayer seller serve`) sends an error report on its own
    /// when a job fails or the daemon hits an unexpected error. Off by default and never written
    /// while off; `maxplayer report auto on|off` sets it. `auto = "never"` wins over it.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub send_on_error: bool,
}
impl ReportsConfig {
    pub fn is_default(&self) -> bool {
        self == &Self::default()
    }

    /// Whether the seller daemon sends automatic error reports: `send_on_error = true` and not
    /// `auto = "never"` (spec §12.1: `never` wins).
    pub fn sends_on_error(&self) -> bool {
        self.send_on_error && self.auto != ReportsAuto::Never
    }
}

/// Buyer-facing packaged config (`~/.maxplayer/config.toml`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MaxplayerConfig {
    /// Optional execution-safety review; enabled unless explicitly skipped.
    #[serde(default)]
    pub review: crate::review::ReviewConfig,
    /// Coordinated v2 privacy rollout. Private admissions fail while a prerequisite
    /// is disabled; no private request is silently published through the public lane.
    #[serde(default, skip_serializing_if = "PrivacyConfig::is_default")]
    pub privacy: PrivacyConfig,
    /// Open-market relay. Absent in the file ⇒ the built-in [`DEFAULT_RELAY_URL`].
    #[serde(default = "default_relay_url")]
    pub relay_url: String,
    /// Base URL of the email registration service (`maxplayer account …`). Absent in the file ⇒
    /// the built-in [`DEFAULT_REGISTRATION_URL`]; never written while
    /// default. Point it at a staging service or a test server with this key or
    /// `MAXPLAYER_REGISTRATION_URL`. NIP-98 requests are signed over `<this><path>`, so it must be
    /// the service's PUBLIC URL.
    #[serde(
        default = "default_registration_url",
        skip_serializing_if = "is_default_registration_url"
    )]
    pub registration_url: String,
    /// Seller-side accept policy: the mints this seller will accept payment at. The first
    /// entry is the mint the seller advertises first and also the buyer-side wallet default
    /// mint (read via [`MaxplayerConfig::default_mint`]). Defaults to `[DEFAULT_MINT_URL]`.
    ///
    /// NOTE: distinct from `extra_mints`. `accepted_mints` is the SELLER accept-policy list;
    /// `extra_mints` is the BUYER wallet's *additional allowed* mints. They are separate
    /// fields with separate meanings and are never merged or repurposed for one another.
    #[serde(default = "default_accepted_mints")]
    pub accepted_mints: Vec<String>,
    /// Per-job spend cap (sats) — the standing spend bound on the money path. Absent ⇒ the built-in
    /// [`DEFAULT_PER_JOB_BUDGET_SATS`]. Issue #378 removed the rolling/total cap: the durable
    /// `spent.jsonl` ledger still records every spend (audit + retry-idempotency), but this per-job cap
    /// is the only gate — every posted and paid job is bounded by this one number.
    #[serde(default = "default_per_job_budget_sats")]
    pub per_job_budget_sats: u64,
    /// Opt-in additional mints for the BUYER wallet (`maxplayer wallet mints add`). The buyer's
    /// default mint stays the first `accepted_mints` entry ([`MaxplayerConfig::default_mint`]);
    /// never invents spendable credit by itself.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_mints: Vec<String>,
    /// REAL-MONEY SWITCH (issue #49). When `true` (issue #378 made this the DEFAULT, because the
    /// shipped `accepted_mints` default is a real minibits mint) the seller `accepted_mints` boot fence
    /// and the buyer pay-path mint resolution admit any well-formed `https://` mint URL — real sats
    /// move. When `false` (explicit opt-OUT) only the testnut/dev allow-list ([`DEFAULT_MINT_URL`]) is
    /// admitted; a real mint is refused fail-closed. It flips ONLY the allow-list check; every other
    /// money gate (creq membership, redeem guard token==payload mint, dust guard, per-job budget cap,
    /// co-signatures) is unchanged — the per-job cap is the standing spend bound on the real path.
    #[serde(default = "default_allow_real_mints")]
    pub allow_real_mints: bool,
    /// Opt-in: a running buyer or seller daemon installs newer stable releases over its own binary
    /// (`maxplayer update auto on|off`). It never restarts anything. Default `false`; never written
    /// while off. Refused together with a custom sandbox image ([`SandboxConfig::custom_image`]).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub auto_update: bool,
    /// With `auto_update`: release candidates are installed too, not only stable releases
    /// (`maxplayer update auto on --rc`). Without `auto_update` it does nothing. Default `false`;
    /// never written while off.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub auto_update_rc: bool,
    /// Optional `[profile] name / about`. Skipped when absent so fresh homes stay unnamed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<ProfileConfig>,
    /// Optional `[seller]` daemon config. Absent until `maxplayer seller` setup writes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seller: Option<SellerConfig>,
    /// Deprecated compatibility field for the removed `[buzz]` persona. Parsed and preserved so
    /// existing homes keep booting, but ignored by all runtime behavior.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub buzz: Option<BuzzConfig>,
    /// Optional `[agents]` table of custom presets: name -> `{ argv = [...] }`. A custom
    /// entry named after a built-in preset (claude|cursor|codex) OVERRIDES that built-in.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub agents: BTreeMap<String, AgentPresetConfig>,
    /// `[seller_memory]` config (read-on-start + retro seams). Defaults when absent.
    #[serde(default, skip_serializing_if = "SellerMemoryConfig::is_default")]
    pub seller_memory: SellerMemoryConfig,
    /// `[seller_announce]` lifecycle-event sink config. Defaults (feature OFF) when absent.
    #[serde(default, skip_serializing_if = "SellerAnnounceConfig::is_default")]
    pub seller_announce: SellerAnnounceConfig,
    /// `[telemetry]` brain/episode stream config. Defaults (armed, no sink/mirror) when absent.
    #[serde(default, skip_serializing_if = "TelemetryConfig::is_default")]
    pub telemetry: TelemetryConfig,
    /// `[seller_heartbeat]` addressable kind-30340 liveness config. Defaults (ON, 300s) when absent.
    #[serde(default, skip_serializing_if = "SellerHeartbeatConfig::is_default")]
    pub seller_heartbeat: SellerHeartbeatConfig,
    /// `[seller_preflight]` boot push-probe config. Defaults (probe ON) when absent.
    #[serde(default, skip_serializing_if = "SellerPreflightConfig::is_default")]
    pub seller_preflight: SellerPreflightConfig,
    /// `[platform_fee]` — the off switch on the seller node's automatic platform fee remittance.
    /// Defaults (automatic remittance ON) when absent. See [`PlatformFeeConfig`] for what it is not.
    #[serde(default, skip_serializing_if = "PlatformFeeConfig::is_default")]
    pub platform_fee: PlatformFeeConfig,
    /// `[buyer_reservation_floor]` local-clock release of an unattempted reservation.
    /// Defaults (feature OFF) when absent.
    #[serde(default, skip_serializing_if = "BuyerReservationFloorConfig::is_default")]
    pub buyer_reservation_floor: BuyerReservationFloorConfig,
    /// `[buyer]` new-award policy and hop planner knobs. Defaults (fee-buffer multiplier 2) when absent.
    #[serde(default, skip_serializing_if = "BuyerConfig::is_default")]
    pub buyer: BuyerConfig,
    /// Optional buyer-side contribution content policy (the content-policy hook). Absent
    /// ⇒ the FLOOR (refuse only empty diffs). Present ⇒ tighten pre-pay with a path allowlist /
    /// forbidden paths / max diff size.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contribution: Option<ContributionPolicyConfig>,
    /// Optional `[sandbox]` executor config. Absent ⇒ the agent command runs pass-through.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<SandboxConfig>,
    /// `[seat]` operator-declared seat colour. Defaults (both fields unstated) when absent.
    #[serde(default, skip_serializing_if = "SeatConfig::is_default")]
    pub seat: SeatConfig,
    /// `[sessions]` multi-turn jobs. Defaults (ON) when absent; never written while default.
    #[serde(default, skip_serializing_if = "SessionsConfig::is_default")]
    pub sessions: SessionsConfig,
    /// `[trade]` token trading hosted by the daemons. Defaults (serve ON, default relays) when
    /// absent; never written while default.
    #[serde(default, skip_serializing_if = "TradeConfig::is_default")]
    pub trade: TradeConfig,
    /// `[swarm]` the buyer daemon's swarm engine. Defaults (OFF) when absent; never written while default.
    #[serde(default, skip_serializing_if = "SwarmConfig::is_default")]
    pub swarm: SwarmConfig,
    /// `[reports]` how `maxplayer report` asks before sending. Defaults (`ask`) when absent; never
    /// written while default.
    #[serde(default, skip_serializing_if = "ReportsConfig::is_default")]
    pub reports: ReportsConfig,
}

/// `[trade]` — token trading (`maxplayer trade`) on this home.
///
/// `serve`: the buyer daemon (`maxplayer buyer serve`) and the seller (`maxplayer seller serve`) host trade's
/// `serve` for this home, so nobody runs `maxplayer trade serve` by hand. Only a home that already
/// trades is served (it has a trade journal, `<home>/trade/trade.sqlite`); a home that never traded
/// gets nothing created. Default **true**; `false` leaves serving to a standalone
/// `maxplayer trade serve`.
///
/// `relays` / `mint_relays`: the market relays and the `nostr://` mint relays trading uses on this
/// home, both by the hosted serve and as the `maxplayer trade` defaults (so commands hand off to
/// it). Empty ⇒ trade's built-in defaults. Checked by trade, not here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TradeConfig {
    pub serve: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub relays: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub mint_relays: Vec<String>,
}
impl Default for TradeConfig {
    fn default() -> Self {
        Self {
            serve: true,
            relays: Vec::new(),
            mint_relays: Vec::new(),
        }
    }
}
impl TradeConfig {
    pub fn is_default(&self) -> bool {
        self == &Self::default()
    }
}

/// `[seat]` — the operator-declared half of the seat's advertisement (#784).
///
/// These are the DISPLAY-ONLY fields of [`crate::heartbeat::SeatCapability`], and they are declared
/// here precisely because they are the fields no probe can answer. A fork name and a machine
/// description are facts about the operator's intent and hardware; nothing the daemon can run
/// measures them.
///
/// ## Why a config key is safe here and forbidden for `capabilities`
///
/// The provenance rule is [`crate::heartbeat::SeatCapability`]'s: **filterable ⟺ machine-sourced**,
/// because a buyer commits sats at award and an operator-typed claim has nothing to contradict it.
/// These two are never filtered — they ride the kind-30340 beat alone and no award decision reads
/// them — so an operator may state them freely. That is the same rule read from its other end, not
/// an exception to it. Adding a FILTERABLE field to this struct would break it; see
/// [`crate::seller_roster::Advertisement::capability`] for the seam that keeps the two halves apart.
///
/// Top-level rather than under `[seller]` for the money-path build boundary that already places
/// [`SandboxConfig`] and [`SellerAnnounceConfig`] here: `SellerConfig`'s literal is built in
/// `seller.rs`, which this must not touch.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeatConfig {
    /// Free-text fork/config colour — e.g. `"my-fork"`. Absent ⇒ the seat states no variant and the
    /// tag is omitted entirely, which is distinct from stating an empty one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_variant: Option<String>,
    /// Free-text machine colour — e.g. `"mac studio, 64GB"`. Absent ⇒ the tag is omitted.
    ///
    /// EXPLICITLY UNVERIFIED. The daemon does not read the machine to check this, and
    /// [`crate::heartbeat::HARDWARE_TAG`] documents why that is acceptable: nothing filters on it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hardware: Option<String>,
}

impl SeatConfig {
    /// True when the operator has declared nothing, so `config.toml` stays clean and the section
    /// only serializes once a knob is set.
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// Buyer-side content policy for contribution verify (the content-policy hook). Maps 1:1
/// to `contribution::ContentPolicy`; kept as a plain config type so `home` need not depend on the
/// git-delivery feature. All fields default to the floor (allow all, forbid none, no cap).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct ContributionPolicyConfig {
    /// Non-empty ⇒ every changed path MUST lie under one of these prefixes (out-of-scope refuse).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_paths: Vec<String>,
    /// A changed path under any of these prefixes is refused (checked before the allowlist).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub forbidden_paths: Vec<String>,
    /// Refuse when summed churn exceeds this many units. `None` ⇒ no cap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_diff_bytes: Option<u64>,
}

/// Serde/default seed for [`MaxplayerConfig::accepted_mints`] (issue #378): a single REAL minibits mint.
/// A fresh config accepts real sats here by default — which is why [`MaxplayerConfig::default`] also flips
/// `allow_real_mints` true, without which `mint_allowed` would refuse this very default. Mint VARIETY
/// (multiple real mints) lives in the market-mode loop, not the shipped default pool.
fn default_accepted_mints() -> Vec<String> {
    vec![DEFAULT_MINIBITS_MINT_URL.to_owned()]
}

/// Serde default for [`MaxplayerConfig::relay_url`] — the built-in [`DEFAULT_RELAY_URL`].
fn default_relay_url() -> String {
    DEFAULT_RELAY_URL.to_owned()
}

/// Serde default for [`MaxplayerConfig::registration_url`].
fn default_registration_url() -> String {
    DEFAULT_REGISTRATION_URL.to_owned()
}

fn is_default_registration_url(url: &str) -> bool {
    url == DEFAULT_REGISTRATION_URL
}

/// Serde default for [`MaxplayerConfig::per_job_budget_sats`] — [`DEFAULT_PER_JOB_BUDGET_SATS`].
fn default_per_job_budget_sats() -> u64 {
    DEFAULT_PER_JOB_BUDGET_SATS
}

/// Serde default for [`MaxplayerConfig::allow_real_mints`] — `true` (issue #378). The shipped
/// `accepted_mints` default is a real mint, so the fence must admit it; `false` here would make the
/// default config refuse its own default mint. Set `allow_real_mints = false` to force testnut-only.
fn default_allow_real_mints() -> bool {
    true
}

/// The single real-mint fence predicate (issue #49), shared by the seller `accepted_mints` boot
/// check and the buyer pay-path mint resolution so both sides gate on the SAME rule.
///
/// - `allow_real_mints == false` (default safety posture): only the testnut/dev allow-list — today
///   that is exactly [`DEFAULT_MINT_URL`].
/// - `allow_real_mints == true` (operator opt-in real-money switch): any well-formed `https://`
///   mint URL, or a well-formed `nostr://<npub>` mint URL (a Cashu mint reached over Nostr relays;
///   see [`crate::mint_wire`]) under exactly the same rule. Full URL validity is re-checked downstream (`MintUrl::from_str` / `Wallet::new`);
///   this predicate only decides the POLICY (the testnut/dev allow-list vs any-https).
pub fn mint_allowed(mint_url: &str, allow_real_mints: bool) -> bool {
    if allow_real_mints {
        if crate::mint_wire::is_nostr_scheme(mint_url) {
            return crate::mint_wire::is_nostr_mint_url(mint_url);
        }
        mint_url
            .strip_prefix("https://")
            .is_some_and(|host| !host.is_empty())
    } else {
        mint_url == DEFAULT_MINT_URL
    }
}

impl MaxplayerConfig {
    /// Buyer-side default mint: the first accepted mint. Falls back to [`DEFAULT_MINT_URL`]
    /// only if the list is empty (boot validation refuses an empty list for sellers). Buyer
    /// wallet ops read a single default mint through this accessor; the seller accept policy
    /// is the full `accepted_mints` list.
    pub fn default_mint(&self) -> &str {
        self.accepted_mints
            .first()
            .map(String::as_str)
            .unwrap_or(DEFAULT_MINT_URL)
    }
}

impl Default for MaxplayerConfig {
    fn default() -> Self {
        Self {
            review: crate::review::ReviewConfig::default(),
            privacy: PrivacyConfig::default(),
            relay_url: DEFAULT_RELAY_URL.to_owned(),
            registration_url: default_registration_url(),
            accepted_mints: default_accepted_mints(),
            per_job_budget_sats: DEFAULT_PER_JOB_BUDGET_SATS,
            extra_mints: Vec::new(),
            allow_real_mints: true,
            auto_update: false,
            auto_update_rc: false,
            profile: None,
            seller: None,
            buzz: None,
            agents: BTreeMap::new(),
            seller_memory: SellerMemoryConfig::default(),
            seller_announce: SellerAnnounceConfig::default(),
            telemetry: TelemetryConfig::default(),
            seller_heartbeat: SellerHeartbeatConfig::default(),
            seller_preflight: SellerPreflightConfig::default(),
            platform_fee: PlatformFeeConfig::default(),
            buyer_reservation_floor: BuyerReservationFloorConfig::default(),
            buyer: BuyerConfig::default(),
            contribution: None,
            sandbox: None,
            seat: SeatConfig::default(),
            sessions: SessionsConfig::default(),
            trade: TradeConfig::default(),
            swarm: SwarmConfig::default(),
            reports: ReportsConfig::default(),
        }
    }
}

/// Resolved packaged home after bootstrap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaxplayerHome {
    pub root: PathBuf,
    pub config: MaxplayerConfig,
    pub key_path: PathBuf,
    pub wallet_dir: PathBuf,
    /// True when this bootstrap call created the key file.
    pub key_created: bool,
}

/// Default home root: `MAXPLAYER_HOME` if set, else `~/.maxplayer`.
pub fn default_home_dir() -> Result<PathBuf, HomeError> {
    if let Ok(override_dir) = std::env::var("MAXPLAYER_HOME") {
        let path = PathBuf::from(override_dir);
        if path.as_os_str().is_empty() {
            return Err(HomeError::Io("MAXPLAYER_HOME is empty".into()));
        }
        return Ok(path);
    }
    let home = std::env::var_os("HOME")
        .ok_or_else(|| HomeError::Io("HOME is unset and MAXPLAYER_HOME was not provided".into()))?;
    default_home_under(Path::new(&home))
}

/// Resolve the default home under `home_base` (`$HOME`) and apply the mobee→maxplayer migration
/// guard. Split out from [`default_home_dir`] so the guard is unit-testable against a temp dir
/// without mutating the process `$HOME`.
///
/// The default home moved from `~/.mobee` to `~/.maxplayer`. If the new path is absent but the old
/// one exists, REFUSE to boot: booting would bootstrap a fresh empty `~/.maxplayer` and leave the
/// wallet, keys, and state stranded in `~/.mobee`. No read-fallback and no auto-move (a move can
/// race a running daemon or cross filesystems); the operator runs the printed one-liner. A fresh
/// box — neither directory present — is NOT caught: it falls through and `bootstrap` creates
/// `~/.maxplayer` normally.
fn default_home_under(home_base: &Path) -> Result<PathBuf, HomeError> {
    let new_default = home_base.join(".maxplayer");
    let old_default = home_base.join(".mobee");
    if !new_default.exists() && old_default.exists() {
        return Err(HomeError::OldHomeNeedsMigration {
            old: old_default,
            new: new_default,
        });
    }
    Ok(new_default)
}

/// Whether `root` already holds an initialized maxplayer home — specifically, whether its key
/// file exists. This is the one fact [`bootstrap`] uses to decide "create a new identity" vs.
/// "use the existing one" (`key_path.exists()`), exposed so a caller that must NEVER silently
/// mint a new identity (e.g. `profile set`, a publish command) can check it BEFORE calling
/// `bootstrap`, rather than after.
pub fn is_initialized(root: impl AsRef<Path>) -> bool {
    root.as_ref().join(KEY_FILE).exists()
}

/// Ensure `root` exists with config, key (`0600`), and `wallet/` dir.
///
/// Idempotent: existing config/key are left in place except dead-mint migration
/// (`testnut.cashu.space` → [`DEFAULT_MINT_URL`]). The persisted `config.toml` is the file layer;
/// the returned [`MaxplayerHome::config`] additionally carries the `MAXPLAYER_*` environment overlay (see
/// the module docs). Never returns the secret key.
pub fn bootstrap(root: impl AsRef<Path>) -> Result<MaxplayerHome, HomeError> {
    let root = root.as_ref().to_path_buf();
    fs::create_dir_all(&root).map_err(|error| HomeError::Io(error.to_string()))?;
    // Owner-only BEFORE anything money-bearing is written inside: config, key, and wallet all land
    // under this dir, and a 0700 container fences them whatever the operator's umask was (#473).
    ensure_dir_owner_only(&root)?;

    let config_path = root.join(CONFIG_FILE);
    let key_path = root.join(KEY_FILE);
    let wallet_dir = root.join(WALLET_DIR);

    let file_config = if config_path.exists() {
        let mut config = load_config(&config_path)?;
        if migrate_dead_mint_url(&mut config) {
            write_config(&config_path, &config)?;
        }
        config
    } else {
        let config = MaxplayerConfig::default();
        // First run: write config.toml WITH short per-field doc comments (issue #376).
        write_config_documented(&config_path, &config)?;
        config
    };

    fs::create_dir_all(&wallet_dir).map_err(|error| HomeError::Io(error.to_string()))?;
    // wallet/ holds mint proofs — spendable ecash — so it is fenced owner-only in its own right, not
    // only by the home dir above (defense in depth if the home dir is later loosened).
    ensure_dir_owner_only(&wallet_dir)?;

    let key_created = if key_path.exists() {
        validate_existing_key(&key_path)?;
        false
    } else {
        write_new_key(&key_path)?;
        true
    };

    let config = apply_env_layer(&file_config, config_env_from_process())?;

    Ok(MaxplayerHome {
        root,
        config,
        key_path,
        wallet_dir,
        key_created,
    })
}

/// Rewrite dead `.cashu.space` testnut hosts to [`DEFAULT_MINT_URL`] across every
/// `accepted_mints` entry. Returns true when any entry changed.
pub fn migrate_dead_mint_url(config: &mut MaxplayerConfig) -> bool {
    let mut changed = false;
    for mint in &mut config.accepted_mints {
        if mint.to_ascii_lowercase().contains(DEAD_TESTNUT_MINT_HOST) {
            *mint = DEFAULT_MINT_URL.to_owned();
            changed = true;
        }
    }
    changed
}

/// Back-compat: a legacy config carrying the single top-level `mint_url = "…"` (pre-
/// `accepted_mints`) folds into `accepted_mints = ["<that value>"]` when the file does not already
/// carry an `accepted_mints` key — the modern list wins when both are present. Never silently drops
/// a configured mint. The legacy key is removed from the table afterward so the typed parse (which
/// refuses unknown fields) never sees it.
fn fold_legacy_mint_url(table: &mut toml::Table) {
    let Some(legacy) = table.remove("mint_url") else {
        return;
    };
    if table.contains_key("accepted_mints") {
        return;
    }
    if let Some(mint) = legacy.as_str() {
        table.insert(
            "accepted_mints".to_owned(),
            toml::Value::Array(vec![toml::Value::String(mint.to_owned())]),
        );
    }
}

/// Issue #378 removed three config surfaces; fold a pre-#378 `config.toml` forward so it still parses
/// under `deny_unknown_fields` instead of bricking on the now-unknown keys (same read-time migration
/// seam as [`fold_legacy_mint_url`], applied before the typed parse). Each step is idempotent on an
/// already-migrated file:
///
/// - top-level `total_budget_sats` is dropped — the rolling cap is gone; the per-job cap and the
///   `spent.jsonl` ledger stay;
/// - `[seller].agent = "x"` folds into `[seller].agents = ["x"]` unless a non-empty `agents` list is
///   already present (never drops a configured harness label), then the key is removed;
/// - each `[seller].agents` entry written as a `{ name, slots }` table collapses to its bare `name`
///   (the per-entry `slots` knob was dead weight — refused above 1 — so nothing is lost).
fn fold_removed_config_fields(table: &mut toml::Table) {
    table.remove("total_budget_sats");

    let Some(seller) = table.get_mut("seller").and_then(toml::Value::as_table_mut) else {
        return;
    };

    // Singular `agent` label → a single-entry `agents` list, unless a real list is already present
    // (the list wins, mirroring `fold_legacy_mint_url`). The legacy key is always removed.
    let legacy_agent = seller.remove("agent");
    let agents_present = seller
        .get("agents")
        .and_then(toml::Value::as_array)
        .is_some_and(|list| !list.is_empty());
    if !agents_present {
        if let Some(label) = legacy_agent.as_ref().and_then(toml::Value::as_str) {
            seller.insert(
                "agents".to_owned(),
                toml::Value::Array(vec![toml::Value::String(label.to_owned())]),
            );
        }
    }

    // `{ name, slots }` table entries → bare name strings.
    if let Some(agents) = seller.get_mut("agents").and_then(toml::Value::as_array_mut) {
        for entry in agents.iter_mut() {
            let name = entry
                .as_table()
                .and_then(|table| table.get("name"))
                .and_then(toml::Value::as_str)
                .map(str::to_owned);
            if let Some(name) = name {
                *entry = toml::Value::String(name);
            }
        }
    }
}

/// Hex-encode the secp256k1 x-only/public view is deferred; this returns the *public* key
/// only when a caller supplies a derived pubkey. For bootstrap status we expose whether a
/// key file exists — use [`read_secret_key_hex`] only inside trusted surfaces that never log it.
pub fn key_file_present(home: &MaxplayerHome) -> bool {
    home.key_path.is_file()
}

/// Read the secret key hex from disk. Callers must not log, print, or put this in MCP tool output.
pub fn read_secret_key_hex(home: &MaxplayerHome) -> Result<String, HomeError> {
    let mut file =
        File::open(&home.key_path).map_err(|error| HomeError::Key(error.to_string()))?;
    let mut contents = String::new();
    file.read_to_string(&mut contents)
        .map_err(|error| HomeError::Key(error.to_string()))?;
    let secret = contents.trim().to_owned();
    validate_secret_hex(&secret)?;
    Ok(secret)
}

/// Read a secret key file that is NOT the home key (e.g. the mint server's `<home>/mint/nostr.key`)
/// with the home key's checks, without bootstrapping anything: a symlink or non-regular file is
/// refused, a group/world-readable mode is re-chmod'd to `0600` (refused if that fails), and the
/// contents must be 64 non-zero hex chars. Callers must not log, print, or return the result.
pub fn read_key_file_hex(path: &Path) -> Result<String, HomeError> {
    let metadata = fs::symlink_metadata(path)
        .map_err(|error| HomeError::Key(format!("{}: {error}", path.display())))?;
    if metadata.file_type().is_symlink() {
        return Err(HomeError::Key(format!(
            "{} is a symlink; refusing to read a key through it",
            path.display()
        )));
    }
    if !metadata.is_file() {
        return Err(HomeError::Key(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    ensure_key_permissions(path)?;
    let mut contents = String::new();
    File::open(path)
        .and_then(|mut file| file.read_to_string(&mut contents))
        .map_err(|error| HomeError::Key(format!("{}: {error}", path.display())))?;
    let secret = contents.trim().to_owned();
    validate_secret_hex(&secret)?;
    Ok(secret)
}

/// The resolved config for `root` (file layer + `MAXPLAYER_*` environment) WITHOUT creating or
/// rewriting anything: no directory, key, `config.toml` or `wallet/` is written, and a dead-mint
/// migration is applied in memory only. An absent `config.toml` resolves to the defaults. For
/// commands that act on another key in the home (`maxplayer account --mint`) and must not mint an
/// agent identity as a side effect.
pub fn resolve_config_read_only(root: impl AsRef<Path>) -> Result<MaxplayerConfig, HomeError> {
    let config_path = root.as_ref().join(CONFIG_FILE);
    let mut file_config = if config_path.exists() {
        load_config(&config_path)?
    } else {
        MaxplayerConfig::default()
    };
    migrate_dead_mint_url(&mut file_config);
    apply_env_layer(&file_config, config_env_from_process())
}

/// Hex-encode the buyer's nostr public key derived from the packaged secret.
/// Safe to return on MCP surfaces (not secret material).
#[cfg(feature = "wallet")]
pub fn public_key_hex(home: &MaxplayerHome) -> Result<String, HomeError> {
    let secret = read_secret_key_hex(home)?;
    let keys = nostr_sdk::Keys::parse(&secret)
        .map_err(|error| HomeError::Key(format!("key parse for pubkey: {error}")))?;
    Ok(keys.public_key().to_hex())
}

/// The FILE layer: read `config.toml` into the typed [`MaxplayerConfig`]. Absent fields fall back to
/// the built-in defaults (so this is already the defaults→file merge); unknown fields refuse with
/// the offending key named. The legacy single `mint_url` folds into `accepted_mints` first.
fn load_config(path: &Path) -> Result<MaxplayerConfig, HomeError> {
    let raw = fs::read_to_string(path).map_err(|error| HomeError::Config(error.to_string()))?;
    parse_config_toml(&raw)
}

/// Parse a `config.toml` document into the file-layer [`MaxplayerConfig`]. Fold legacy `mint_url` and the
/// issue #378 removed fields, then typed-parse under `deny_unknown_fields` so any other unknown key
/// (at any depth) refuses. `pub(crate)` so sibling modules' tests can exercise the read-time migration.
pub(crate) fn parse_config_toml(raw: &str) -> Result<MaxplayerConfig, HomeError> {
    let mut table: toml::Table =
        toml::from_str(raw).map_err(|error| HomeError::Config(format!("config.toml: {error}")))?;
    fold_legacy_mint_url(&mut table);
    fold_removed_config_fields(&mut table);
    // LOAD-BEARING: Table -> try_into preserves dotted field-path attribution on value errors.
    // Do not replace it with toml::from_str::<MaxplayerConfig>: the document deserializer sets
    // span/raw context, suppressing the `in `<field>`` annotation the #381 test relies on.
    let config: MaxplayerConfig = table
        .try_into()
        .map_err(|error| HomeError::Config(format!("config.toml: {error}")))?;
    config.review.validate().map_err(HomeError::Config)?;
    for (name, preset) in &config.agents {
        preset
            .validate(name)
            .map_err(|error| HomeError::Config(format!("config.toml: {error}")))?;
    }
    Ok(config)
}

/// `MAXPLAYER_`-prefixed environment variables that are operational/test seams, **not**
/// [`MaxplayerConfig`] fields (home resolution and the daemon test overrides read these directly). They
/// are excluded from the env config layer so they neither collide with a field nor — under
/// `deny_unknown_fields` — refuse resolution. None of these collide with a real field's canonical
/// `MAXPLAYER_*` spelling, so excluding them costs no config coverage.
const RESERVED_ENV_VARS: &[&str] = &[
    "MAXPLAYER_HOME",
    // Set by the daemon for a hook agent (docs/specs/hook-agents.md §5.1), so a `maxplayer` command
    // the seller's agent runs does not refuse them as unknown config fields.
    "MAXPLAYER_HOOK_V",
    "MAXPLAYER_HOOK_RUN",
    "MAXPLAYER_VERBOSE",
    "MAXPLAYER_HEARTBEAT_INTERVAL_SECS",
    "MAXPLAYER_HEARTBEAT_ENABLED",
    "MAXPLAYER_HEARTBEAT_STALL_MISSED_INTERVALS",
    "MAXPLAYER_WRAP_BACKFILL_INTERVAL_SECS",
    "MAXPLAYER_AWARD_SWEEP_INTERVAL_SECS",
    "MAXPLAYER_SELLER_BOOT_PUSH_PREFLIGHT",
    "MAXPLAYER_GIT_CREDENTIAL_NOSTR",
    "MAXPLAYER_ACP_SMOKE",
    "MAXPLAYER_ACP_SMOKE_CMD",
    "MAXPLAYER_EVALS_SNAPSHOT_DIR",
    // `maxplayer mint` / `doctor`: where the latest-release check asks (tests point it at a file).
    "MAXPLAYER_RELEASES_LATEST_URL",
    // The daemons' automatic update (`auto_update`): how often it checks and the release directory
    // it downloads from (tests; the latter is `maxplayer update --from` for a daemon).
    "MAXPLAYER_AUTO_UPDATE_POLL_SECS",
    "MAXPLAYER_AUTO_UPDATE_FROM",
    // `maxplayer team watch --notify`: the team id it passes to the notify command. The team
    // relay is the home's `relay_url` (MAXPLAYER_RELAY_URL), so it has no variable of its own.
    "MAXPLAYER_TEAM",
    // Test deployments only: the team invite key their registration service holds.
    "MAXPLAYER_TEAM_INVITE_PUBKEY",
    // `maxplayer account link`: where the website's legal versions manifest is read (tests point it
    // at a fake; empty = this build's terms and privacy versions only).
    "MAXPLAYER_LEGAL_VERSIONS_URL",
    // No effect since the skill pages are compiled in. Still accepted: refusing it would fail every
    // command for whoever has it set.
    "MAXPLAYER_SKILL_INDEX_URL",
    // `maxplayer webhook --secret-env MAXPLAYER_WEBHOOK_SECRET`: a webhook secret, not config.
    "MAXPLAYER_WEBHOOK_SECRET",
    // `maxplayer webhook --token-env MAXPLAYER_WEBHOOK_TOKEN`: a claude-routine token, not config.
    "MAXPLAYER_WEBHOOK_TOKEN",
    // `maxplayer webhook --header-env MAXPLAYER_WEBHOOK_HEADER`: a custom header line, not config.
    "MAXPLAYER_WEBHOOK_HEADER",
];

/// [`MaxplayerConfig`] fields whose env value is a comma-separated list. The env source must be told
/// which keys parse into a sequence — a scalar `String` field must not be split. Keyed by the
/// resolved (lowercase, `.`-nested) config path. `agents.<name>.argv` is intentionally absent: the
/// map keys are dynamic and cannot be pre-registered, so multi-token agent argv is file-only.
const LIST_ENV_KEYS: &[&str] = &[
    "buyer.blocked_sellers",
    "accepted_mints",
    "extra_mints",
    "seller.agent_command",
    "seller_announce.command",
    "telemetry.command",
    "contribution.allowed_paths",
    "contribution.forbidden_paths",
    "trade.relays",
    "trade.mint_relays",
];

/// The process environment's config-layer variables: every `MAXPLAYER_`-prefixed var that is not a
/// reserved operational seam ([`RESERVED_ENV_VARS`]).
fn config_env_from_process() -> HashMap<String, String> {
    std::env::vars()
        .filter(|(key, _)| key.starts_with("MAXPLAYER_") && !RESERVED_ENV_VARS.contains(&key.as_str()))
        .collect()
}

/// Overlay the ENV layer on a resolved defaults/file [`MaxplayerConfig`]. `env` is the pre-filtered
/// `MAXPLAYER_*` map ([`config_env_from_process`] in production; tests inject one). A malformed value
/// (wrong type) or an unknown `MAXPLAYER_<FIELD>` refuses fail-closed, naming the offending key.
fn apply_env_layer(base: &MaxplayerConfig, env: HashMap<String, String>) -> Result<MaxplayerConfig, HomeError> {
    // The `config` crate lowercases and strips the prefix, so its `deny_unknown_fields` refusal names
    // the derived FIELD (e.g. `sandbox_ro_paths`), not the `MAXPLAYER_*` variable the operator set.
    // Keep the caller's keys so [`reserved_namespace_hint`] can re-point the refusal at that variable.
    let env_keys: Vec<String> = env.keys().cloned().collect();
    let mut environment = config::Environment::with_prefix("MAXPLAYER")
        .prefix_separator("_")
        .separator("__")
        .try_parsing(true)
        .list_separator(",")
        .ignore_empty(true)
        .source(Some(env));
    for key in LIST_ENV_KEYS {
        environment = environment.with_list_parse_key(key);
    }
    // Config::try_from flattens map keys into path expressions, corrupting
    // literal keys such as reviewer URLs (':'/'/') and agent names with dots.
    // A structured JSON source preserves those keys while the environment
    // source still uses its intentional __-separated override paths.
    let base_json = serde_json::to_string(base)
        .map_err(|error| HomeError::Config(format!("MAXPLAYER_* environment layer: {error}")))?;
    config::Config::builder()
        .add_source(config::File::from_str(&base_json, config::FileFormat::Json))
        .add_source(environment)
        .build()
        .map_err(|error| HomeError::Config(format!("MAXPLAYER_* environment layer: {error}")))?
        .try_deserialize::<MaxplayerConfig>()
        .map_err(|error| {
            HomeError::Config(reserved_namespace_hint(
                format!("MAXPLAYER_* environment layer: {error}"),
                &env_keys,
            ))
        })
}

/// Turn a `config`-crate `deny_unknown_fields` refusal into one that names the `MAXPLAYER_*` variable
/// the operator actually set (not just the derived field) and states the reserved-namespace rule.
///
/// The crate reports the derived field name (lowercased leaf, e.g. `sandbox_ro_paths` for
/// `MAXPLAYER_SANDBOX_RO_PATHS`, or `bogus` under key `seller` for `MAXPLAYER_SELLER__BOGUS`). We match
/// that leaf back to `env_keys` — the exact variables handed in — so the message points at what the
/// operator typed. Only unknown-field refusals are enriched; malformed-value errors (which already name
/// their key) pass through untouched.
fn reserved_namespace_hint(message: String, env_keys: &[String]) -> String {
    let Some(leaf) = message
        .split("unknown field `")
        .nth(1)
        .and_then(|rest| rest.split('`').next())
    else {
        return message;
    };
    // The offending variable(s): a MAXPLAYER_* key whose derived leaf (last `__`-segment, lowercased)
    // is the field the crate rejected. Usually exactly one; if none/ambiguous, keep the teaching text
    // without naming a specific variable rather than guess.
    let offenders: Vec<&str> = env_keys
        .iter()
        .filter(|key| {
            key.strip_prefix("MAXPLAYER_")
                .map(|suffix| suffix.to_ascii_lowercase())
                .and_then(|lowered| lowered.rsplit("__").next().map(str::to_owned))
                .as_deref()
                == Some(leaf)
        })
        .map(String::as_str)
        .collect();
    let named = match offenders.as_slice() {
        [one] => format!(" — from environment variable {one}"),
        [] => String::new(),
        many => format!(" — from one of these variables: {}", many.join(", ")),
    };
    format!(
        "{message}{named}. The whole MAXPLAYER_ prefix is reserved for maxplayer config: every \
         MAXPLAYER_* variable must map to a config field — nested fields join with a double \
         underscore, e.g. MAXPLAYER_SELLER__RATE_SATS — or be a known operational seam, e.g. \
         MAXPLAYER_HOME. An unrecognized MAXPLAYER_* variable is refused fail-closed, never ignored. \
         Fix the spelling (a single '_' where a nested '__' was meant reads as an unknown top-level \
         field) or unset the variable."
    )
}

fn write_config(path: &Path, config: &MaxplayerConfig) -> Result<(), HomeError> {
    config.review.validate().map_err(HomeError::Config)?;
    let raw = toml::to_string_pretty(config)
        .map_err(|error| HomeError::Config(error.to_string()))?;
    // Crash-atomic rewrite: config.toml holds money-adjacent state (budget caps, accepted mints), so
    // a truncating write that dies mid-flush must never leave it empty/half-written. temp → sync →
    // rename → dir-fsync.
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    crate::durable::write_atomic(dir, path, raw.as_bytes())
        .map_err(|error| HomeError::Io(error.to_string()))
}

/// First-run variant of [`write_config`] (issue #376): the same crash-atomic write, but the serialized
/// body is annotated with short per-field doc comments describing the money-relevant defaults. The
/// comments are TOML comments (ignored on parse), so the file still round-trips byte-for-byte through
/// [`parse_config_toml`]. Only bootstrap's fresh-config branch uses this; later `save_config` rewrites
/// are bare, so an operator's edited value is never re-annotated with a default they changed.
fn write_config_documented(path: &Path, config: &MaxplayerConfig) -> Result<(), HomeError> {
    let raw = documented_config_toml(config)?;
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    crate::durable::write_atomic(dir, path, raw.as_bytes())
        .map_err(|error| HomeError::Io(error.to_string()))
}

/// Render `config` as TOML with a header block and short `#` doc comments above the money-relevant
/// default keys (issue #376). The body is the ordinary `toml::to_string_pretty` output, so the result
/// parses back to an equal config; the comments are onboarding for the operator who first opens the
/// file — most importantly, that the shipped defaults move REAL sats.
fn documented_config_toml(config: &MaxplayerConfig) -> Result<String, HomeError> {
    // Doc lines injected above the first serialized line whose key matches. Keyed by field name, so
    // order-independent; a key not present in the (skip-defaulted) output is simply not annotated.
    const FIELD_DOCS: &[(&str, &[&str])] = &[
        ("relay_url", &["Open-market relay this node publishes offers to and reads from."]),
        (
            "accepted_mints",
            &[
                "Mints this seller accepts; the first is also the buyer wallet's default mint.",
                "⚠ THE SHIPPED DEFAULT IS A REAL MINT (minibits) — a fresh node moves REAL sats.",
                "For testnut/dev only, set a test mint here AND allow_real_mints = false below.",
            ],
        ),
        (
            "per_job_budget_sats",
            &[
                "Per-job spend cap (sats): the standing bound on every job posted or paid. There is",
                "no total cap — the spent.jsonl ledger records every spend for audit. Raise with care.",
            ],
        ),
        (
            "allow_real_mints",
            &[
                "Real-money switch — TRUE by default so the fence admits the real default mint above.",
                "Set false to force testnut/dev-only (any real mint is then refused fail-closed).",
            ],
        ),
        (
            "auto_remit",
            &[
                "Seller platform fee auto-remittance: after each collected payment the node pays the",
                "accrued platform fee to the platform's fixed Lightning address. Set false to STOP the",
                "automatic attempt — an operational valve, not a waiver: the fee keeps accruing and stays",
                "owed (`maxplayer seller fees remit --confirm` pays it by hand). Cannot change rate/address.",
            ],
        ),
    ];

    let body =
        toml::to_string_pretty(config).map_err(|error| HomeError::Config(error.to_string()))?;
    let mut out = String::new();
    out.push_str("# maxplayer config.toml — written on first run.\n");
    out.push_str("# Edit freely. Comments are NOT preserved when the app rewrites this file\n");
    out.push_str("# (e.g. `maxplayer seller serve` setup or a wallet change).\n");
    out.push_str("# ⚠ This node's DEFAULTS accept and pay REAL sats — see accepted_mints.\n\n");
    for line in body.lines() {
        let key = line.split('=').next().unwrap_or("").trim();
        if let Some((_, docs)) = FIELD_DOCS.iter().find(|(name, _)| *name == key) {
            for doc in *docs {
                out.push_str("# ");
                out.push_str(doc);
                out.push('\n');
            }
        }
        out.push_str(line);
        out.push('\n');
    }
    // Onboarding (issue #376, extended): a commented [sandbox] template. A default config has NO
    // [sandbox] section — pass-through — so there is no key to annotate; instead the options are
    // shown inline, including the one difference that bites: gVisor (`runtime = "runsc"`) is
    // Linux-only, and a Mac seat omits it. Every line is a comment, so the file still round-trips
    // through parse_config_toml unchanged (the test asserts this).
    out.push('\n');
    out.push_str(
        r#"# --- [sandbox]: how an awarded job runs. Uncomment ONE option below. ---
# With no [sandbox] section (the default here) the agent runs PASS-THROUGH:
# directly as this daemon, with no isolation. A seat that strangers can reach
# — one that claims open-pool work OR accepts targeted offers from buyers it
# has not named — is refused at the boot gate until a real sandbox is
# configured.
#
# USE DOCKER. It is the only mode with a kernel boundary and egress
# containment, and the only one that exists on macOS.
#
# Option A - docker on LINUX. gVisor (runsc) is the primary boundary. Install
# it first (docs/SANDBOXING.md), then confirm:  docker info | grep -i runsc
# One host step:  docker network create maxplayer-jobs
# The image is supplied by this binary (a version-pinned GHCR ref); leave it
# unset. `doctor` prints the exact `docker pull` command if it is not present.
# LOCAL DEV: the default ref is `:v<this build's version>`, which is NOT
# published for dev builds — set `image` to a locally-built tag (e.g.
# "maxplayer-sandbox:latest") to override, or the default will fail to pull.
#   [sandbox]
#   mode = "docker"
#   network = "maxplayer-jobs"         # turns egress containment on for this seat
#   proxy_port_range = "9100-9199"     # REQUIRED once network is set; size it >= [seller] slots
#   runtime = "runsc"                  # gVisor - LINUX ONLY
#   # image = "ghcr.io/you/custom:tag" # ONLY to run a fully-custom image; NOT a version pin
#   # image = "maxplayer-sandbox:latest" # LOCAL DEV: your locally-built tag (default GHCR ref is unpublished for dev)
#   # forward_env = ["MY_AGENT_TOKEN"] # extra env names, atop the built-in auth allowlist
#
# Proxy swap - offer a vendor-hosted MCP server to jobs. The credential stays
# on the host; the job holds a per-job placeholder that only the proxy can
# redeem. Scope the credential AT THE VENDOR (read-only, one repository): the
# proxy constrains the destination, not the operations. Repeat the table for
# each tool. Docs: docs/specs/seller-tool-onboarding/10-routing-and-options.md
#   [[sandbox.mcp_tools]]
#   name = "github"                                      # the MCP server name the agent sees
#   url = "https://api.githubcopilot.com/mcp/readonly"   # the vendor's MCP endpoint; GitHub's read-only one
#   credential = { path = "/ABSOLUTE/path/github-mcp.json", field = "token" }  # host file, never mounted
#   # transport = "stdio"                                # default; "http" only for a harness that maps it (claude)
#
# Holder - hold vendor CLIs logged in, each in its own persistent container, and
# offer the operations you declare to every job over a per-job socket per tool.
# The credential and the login stay in the holder; a job gets a socket and nothing
# else. Build each holder image from the kit (crates/maxplayer-tool-kit) with the
# vendor CLI inside. Repeat the table per tool; server_name must be unique. Needs
# Docker Engine 26+. Docs: the kit's templates/README.md
#   [[sandbox.held_tools]]
#   server_name = "figma"                                 # the MCP server name the agent sees; names the holder too
#   image = "my-figma-holder:latest"                      # tool-holderd + holderctl + the vendor CLI
#   config = "/ABSOLUTE/path/figma-offering.json"         # the offering (operations, params, vendor URL)
#   credential_file = "/ABSOLUTE/path/figma-cred.json"    # host file, mounted read-only into the holder only
#   # required = false                                    # true: refuse to boot/run without the tool
#
# Option B - docker on macOS. Docker Desktop cannot load runsc, so OMIT the
# runtime line; the platform VM is the boundary. Otherwise identical to A.
#   [sandbox]
#   mode = "docker"
#   network = "maxplayer-jobs"
#   proxy_port_range = "9100-9199"
#   # (no runtime line on macOS; image defaulted by the binary as in Option A)
#
# LINK THE MODEL ACCOUNT FIRST. Maxplayer does not authenticate cursor, claude
# or codex - the adapter starts the vendor CLI and that CLI must already be
# logged in, as the seller service user. Full walkthrough, per provider:
# docs/SELLER-QUICKSTART.md "3a. Link your model account".
#
# THE CREDENTIAL DOES NOT CROSS INTO THE CONTAINER. A container inherits no
# home directory and no macOS Keychain, so a `claude /login` credential is
# unreachable inside the container. `doctor` still passes - it runs no agent
# turn - but the pre-advertise probe runs INSIDE the container and FAILS, so the
# seat never advertises rather than advertising and failing every job. A seat
# that will not advertise under docker is usually THIS. Put a token in the
# DAEMON's own environment - for claude, CLAUDE_CODE_OAUTH_TOKEN from
# `claude setup-token`.
#
# Option C - launcher, ONLY for a Linux box that cannot run docker. Weaker: no
# kernel boundary, no egress containment. Full bwrap example: docs/DOCKER.md
#   [sandbox]
#   mode = "launcher"
#   launcher = ["bwrap", "--unshare-all", "--die-with-parent", "..."]
"#,
    );
    Ok(out)
}

/// Persist an explicit config change to `config.toml`, keeping `MAXPLAYER_*` overrides runtime-only.
///
/// The file is the durable layer; the `MAXPLAYER_*` environment is an overlay applied at load
/// ([`apply_env_layer`]) and never written back. `edit` receives the file-only view (defaults +
/// current file, no env) and applies the caller's explicit change; that view is written, so an
/// env-origin value the caller did not choose cannot leak into the file. `home.config` is then
/// refreshed through the full layer pipeline so the in-process struct still reflects env.
pub fn save_config(
    home: &mut MaxplayerHome,
    edit: impl FnOnce(&mut MaxplayerConfig),
) -> Result<(), HomeError> {
    let config_path = home.root.join(CONFIG_FILE);
    let mut file_config = if config_path.exists() {
        load_config(&config_path)?
    } else {
        MaxplayerConfig::default()
    };
    edit(&mut file_config);
    write_config(&config_path, &file_config)?;
    home.config = apply_env_layer(&file_config, config_env_from_process())?;
    Ok(())
}

/// Reload `config.toml` into `home.config` without touching the key file. Routes through the same
/// layer pipeline as [`bootstrap`]: file layer then `MAXPLAYER_*` environment overlay.
pub fn reload_config(home: &mut MaxplayerHome) -> Result<(), HomeError> {
    let mut file_config = load_config(&home.root.join(CONFIG_FILE))?;
    if migrate_dead_mint_url(&mut file_config) {
        write_config(&home.root.join(CONFIG_FILE), &file_config)?;
    }
    home.config = apply_env_layer(&file_config, config_env_from_process())?;
    Ok(())
}

fn validate_existing_key(path: &Path) -> Result<(), HomeError> {
    ensure_key_permissions(path)?;
    let mut file = File::open(path).map_err(|error| HomeError::Key(error.to_string()))?;
    let mut contents = String::new();
    file.read_to_string(&mut contents)
        .map_err(|error| HomeError::Key(error.to_string()))?;
    validate_secret_hex(contents.trim())
}

/// Existing keys must be `0600`. Too-open modes are re-chmod'd; if that fails, refuse.
fn ensure_key_permissions(path: &Path) -> Result<(), HomeError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let metadata =
            fs::metadata(path).map_err(|error| HomeError::Key(error.to_string()))?;
        let mode = metadata.permissions().mode() & 0o777;
        if mode & 0o077 == 0 {
            return Ok(());
        }
        let mut permissions = metadata.permissions();
        permissions.set_mode(0o600);
        fs::set_permissions(path, permissions)
            .map_err(|error| HomeError::Key(format!(
                "key file permissions too open ({mode:#o}); re-chmod 0600 failed: {error}"
            )))?;
        let after = fs::metadata(path)
            .map_err(|error| HomeError::Key(error.to_string()))?
            .permissions()
            .mode()
            & 0o777;
        if after & 0o077 != 0 {
            return Err(HomeError::Key(format!(
                "key file permissions too open ({mode:#o}); refused to leave open (still {after:#o})"
            )));
        }
    }
    Ok(())
}

/// A home/wallet directory must be owner-only (`0700`), so seller state — which on a shared host IS
/// the wallet (key, mint proofs, config, job workdirs) — cannot be read by another local user (#473).
///
/// Owner-only is made a property of the PRODUCT here rather than of the operator's `umask`: the rc.3
/// exposure was a seat whose state defaulted broader than owner-only until a systemd `UMask=0077`
/// happened to tighten it, so every operator who did not replicate that unit was exposed. A `0700`
/// container dir fences everything inside it (traversal is denied), so this is the load-bearing bind.
///
/// Mirrors [`ensure_key_permissions`]: idempotent (a dir already owner-only is untouched), it re-chmods
/// an existing too-open dir — the real upgrade case, a seat created by an older binary under a `0022`
/// umask is `0755` — and REFUSES rather than leaving money-bearing state group/world-accessible, the
/// same fail-closed posture the key file already takes. A no-op on non-unix (no POSIX mode to enforce).
fn ensure_dir_owner_only(path: &Path) -> Result<(), HomeError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let metadata = fs::metadata(path).map_err(|error| HomeError::Io(error.to_string()))?;
        let mode = metadata.permissions().mode() & 0o777;
        if mode & 0o077 == 0 {
            return Ok(());
        }
        let mut permissions = metadata.permissions();
        permissions.set_mode(0o700);
        fs::set_permissions(path, permissions).map_err(|error| {
            HomeError::Io(format!(
                "home directory {} permissions too open ({mode:#o}); re-chmod 0700 failed: {error}",
                path.display()
            ))
        })?;
        let after = fs::metadata(path)
            .map_err(|error| HomeError::Io(error.to_string()))?
            .permissions()
            .mode()
            & 0o777;
        if after & 0o077 != 0 {
            return Err(HomeError::Io(format!(
                "home directory {} permissions too open ({mode:#o}); refused to leave open (still {after:#o})",
                path.display()
            )));
        }
    }
    Ok(())
}

fn validate_secret_hex(secret: &str) -> Result<(), HomeError> {
    if secret.len() != 64 {
        return Err(HomeError::Key(format!(
            "secret key must be 64 hex chars, got {}",
            secret.len()
        )));
    }
    if !secret.chars().all(|ch| ch.is_ascii_hexdigit()) {
        return Err(HomeError::Key("secret key must be hex".into()));
    }
    if secret.chars().all(|ch| ch == '0') {
        return Err(HomeError::Key("secret key must be non-zero".into()));
    }
    Ok(())
}

fn write_new_key(path: &Path) -> Result<(), HomeError> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|error| HomeError::Key(error.to_string()))?;
    if bytes.iter().all(|&byte| byte == 0) {
        return Err(HomeError::Key("generated an all-zero key".into()));
    }
    let secret = hex::encode(bytes);

    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .map_err(|error| HomeError::Key(error.to_string()))?;
    file.write_all(secret.as_bytes())
        .map_err(|error| HomeError::Key(error.to_string()))?;
    file.write_all(b"\n")
        .map_err(|error| HomeError::Key(error.to_string()))?;
    file.sync_all()
        .map_err(|error| HomeError::Key(error.to_string()))?;
    // The key is written once and never rewritten, but its directory ENTRY must be fsync'd or a
    // power-loss right after creation can drop the only copy of the identity/spend key — locking
    // any funds already received. sync_all on the file alone does not make the new entry durable.
    if let Some(parent) = path.parent() {
        crate::durable::sync_dir(parent).map_err(|error| HomeError::Key(error.to_string()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    /// `[sessions]` defaults ON: unset `enabled` reads as on but not as explicitly chosen, and the
    /// disk budget follows that (5 GiB unset, 20 GiB with `enabled = true`, an explicit value wins).
    /// An explicit `enabled = false` still turns sessions off. Parsed from real `config.toml` text,
    /// and a default home still writes no `[sessions]` table.
    #[test]
    fn sessions_default_on_and_explicit_settings_parse_from_config_toml() {
        let unset = parse_config_toml("").unwrap().sessions;
        assert!(unset.enabled());
        assert!(!unset.explicitly_enabled());
        assert_eq!(unset.disk_budget(), DEFAULT_SESSION_DISK_BUDGET_BYTES_UNSET);
        let table_only = parse_config_toml("[sessions]\nlifetime_secs = 60\n")
            .unwrap()
            .sessions;
        assert!(table_only.enabled() && !table_only.explicitly_enabled());

        let on = parse_config_toml("[sessions]\nenabled = true\n")
            .unwrap()
            .sessions;
        assert!(on.enabled() && on.explicitly_enabled());
        assert_eq!(on.disk_budget(), DEFAULT_SESSION_DISK_BUDGET_BYTES);

        let off = parse_config_toml("[sessions]\nenabled = false\n")
            .unwrap()
            .sessions;
        assert!(!off.enabled() && !off.explicitly_enabled());

        let sized = parse_config_toml("[sessions]\ndisk_budget_bytes = 1234\n")
            .unwrap()
            .sessions;
        assert_eq!(sized.disk_budget(), 1234);
        let sized_on = parse_config_toml("[sessions]\nenabled = true\ndisk_budget_bytes = 1234\n")
            .unwrap()
            .sessions;
        assert_eq!(sized_on.disk_budget(), 1234);

        // Round trip: an explicit setting is written back as written; the default writes nothing.
        let mut config = MaxplayerConfig::default();
        assert!(!toml::to_string(&config).unwrap().contains("sessions"));
        config.sessions.enabled = Some(false);
        let reloaded = parse_config_toml(&toml::to_string(&config).unwrap()).unwrap();
        assert_eq!(reloaded.sessions.enabled, Some(false));
    }

    /// A `[sessions]` table that sets neither `enabled` nor `disk_budget_bytes` is written back by
    /// `save_config` without them, and re-reads as on by default with the 5 GiB budget.
    #[test]
    fn a_partial_sessions_table_is_written_back_without_unset_keys() {
        let root = temp_home("sessions-partial");
        let _ = fs::remove_dir_all(&root);
        let mut home = bootstrap(&root).expect("bootstrap");
        fs::write(
            home.root.join(CONFIG_FILE),
            "[sessions]\nlifetime_secs = 60\n",
        )
        .expect("write");
        save_config(&mut home, |_| {}).expect("save");
        let raw = fs::read_to_string(home.root.join(CONFIG_FILE)).expect("read config.toml");
        let table = raw
            .split("[sessions]")
            .nth(1)
            .expect("[sessions] written back");
        let table = table.split("\n[").next().unwrap();
        assert!(table.contains("lifetime_secs = 60"), "{raw}");
        assert!(!table.contains("enabled"), "{raw}");
        assert!(!table.contains("disk_budget_bytes"), "{raw}");
        let sessions = load_config(&home.root.join(CONFIG_FILE))
            .expect("reload")
            .sessions;
        assert_eq!(sessions.enabled, None);
        assert_eq!(sessions.disk_budget(), 5 * 1024 * 1024 * 1024);
        let _ = fs::remove_dir_all(&root);
    }

    /// `MAXPLAYER_SESSIONS__ENABLED` overrides both ways; without it `enabled` stays unset through
    /// the env layer's JSON bridge.
    #[test]
    fn sessions_enabled_env_override_reads_both_ways() {
        let base = MaxplayerConfig::default();
        let unset = apply_env_layer(&base, env(&[])).expect("no env").sessions;
        assert_eq!(unset.enabled, None);
        assert_eq!(unset.disk_budget(), 5 * 1024 * 1024 * 1024);
        let off = apply_env_layer(&base, env(&[("MAXPLAYER_SESSIONS__ENABLED", "false")]))
            .expect("env off")
            .sessions;
        assert_eq!(off.enabled, Some(false));
        assert!(!off.enabled());
        let on = apply_env_layer(&base, env(&[("MAXPLAYER_SESSIONS__ENABLED", "true")]))
            .expect("env on")
            .sessions;
        assert!(on.explicitly_enabled());
        assert_eq!(on.disk_budget(), 20 * 1024 * 1024 * 1024);
        let budget = apply_env_layer(
            &base,
            env(&[("MAXPLAYER_SESSIONS__DISK_BUDGET_BYTES", "1024")]),
        )
        .expect("env budget")
        .sessions;
        assert_eq!(budget.disk_budget(), 1024);
    }

    fn temp_home(label: &str) -> PathBuf {
        let id = NEXT.fetch_add(1, Ordering::SeqCst);
        std::env::temp_dir().join(format!(
            "maxplayer-home-{label}-{}-{id}",
            std::process::id()
        ))
    }

    #[cfg(unix)]
    #[test]
    fn read_key_file_hex_applies_the_home_key_checks_and_creates_nothing() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let key = tmp.path().join("nostr.key");
        let secret = "ab".repeat(32);
        fs::write(&key, format!("{secret}\n")).unwrap();
        fs::set_permissions(&key, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(read_key_file_hex(&key).unwrap(), secret);
        assert_eq!(
            fs::metadata(&key).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let link = tmp.path().join("link.key");
        std::os::unix::fs::symlink(&key, &link).unwrap();
        assert!(
            read_key_file_hex(&link)
                .unwrap_err()
                .to_string()
                .contains("symlink")
        );
        assert!(
            read_key_file_hex(tmp.path()).is_err(),
            "a directory is refused"
        );
        fs::write(tmp.path().join("bad.key"), "0".repeat(64)).unwrap();
        assert!(read_key_file_hex(&tmp.path().join("bad.key")).is_err());
        assert!(read_key_file_hex(&tmp.path().join("absent.key")).is_err());
        let config = resolve_config_read_only(tmp.path()).unwrap();
        assert_eq!(config.registration_url, DEFAULT_REGISTRATION_URL);
        let mut names: Vec<_> = fs::read_dir(tmp.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(
            names,
            ["bad.key", "link.key", "nostr.key"],
            "nothing was created"
        );
    }

    #[test]
    fn codex_session_config_loads_from_disk_and_rejects_unsafe_fields() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        let config = "[sandbox]\nmode='docker'\n[sandbox.harnesses.codex]\nmodel='gpt-5.6-sol'\nreasoning_effort='high'\n";
        fs::write(&path, config).unwrap();
        let parsed = load_config(&path).unwrap();
        let selected = parsed.sandbox.unwrap().harnesses.codex.unwrap();
        assert_eq!(selected.model, "gpt-5.6-sol");
        assert_eq!(selected.reasoning_effort, CodexReasoningEffort::High);
        for invalid in [
            config.replace("'high'", "'extreme'"),
            config.replace("gpt-5.6-sol", "gpt-5.6-sol[high]"),
            config.replace("gpt-5.6-sol", ""),
            format!("{config}base_url='https://elsewhere'\n"),
            format!("{config}model_provider='other'\n"),
        ] {
            fs::write(&path, invalid).unwrap();
            assert!(load_config(&path).is_err());
        }
        fs::write(&path, "[sandbox]\nmode='docker'\n").unwrap();
        assert!(
            load_config(&path)
                .unwrap()
                .sandbox
                .unwrap()
                .harnesses
                .codex
                .is_none()
        );
    }

    /// #487: the suggested seller claim floor is the rate buyers are told to post at. A fresh
    /// seller that accepts the offered default must not land below it.
    #[test]
    fn default_rate_sats_is_the_market_floor() {
        assert_eq!(DEFAULT_RATE_SATS, 100);
    }

    /// The positive control. Without it every rejection below would be satisfied by a predicate
    /// that simply answered `false`.
    /// The positive control for the SHAPE predicate. Without it every rejection below would be
    /// satisfied by a predicate that simply answered `false`.
    ///
    /// ⚠ `0123456789abcdef…` is asserted here DELIBERATELY and it is correct: it IS wire-shaped.
    /// It is also unreachable, because it has no curve point — and that gap is the whole reason
    /// [`buyer_pubkey_is_reachable`] exists. Asserting it here is not a bug being pinned; the bug
    /// was the CALLERS binding a reachability question to this shape-only answer.
    #[test]
    fn a_wire_form_buyer_pubkey_is_wire_shaped() {
        assert!(buyer_pubkey_is_wire_shaped(&"a1".repeat(32)));
        assert!(buyer_pubkey_is_wire_shaped(&"0123456789abcdef".repeat(4)));
    }

    /// x-coordinate of the secp256k1 generator: a key that provably exists, used as the positive
    /// control so a strict predicate that always answered `false` cannot pass the rejections below.
    #[cfg(feature = "gateway")]
    const GENERATOR_X: &str = "79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798";

    #[cfg(feature = "gateway")]
    #[test]
    fn a_real_curve_point_is_reachable() {
        assert!(
            buyer_pubkey_is_reachable(GENERATOR_X),
            "the generator's x-coordinate is a valid x-only key and must count as a route in"
        );
    }

    /// ⛔ THE OPERATOR-FACING RULE MUST NOT CLAIM SOMETHING THIS FILE REFUTES. The predicate has no
    /// provenance signal — it cannot tell copied bytes from typed ones — and `GENERATOR_X` is
    /// hand-entered right here and reachable. So any wording that groups hand entry with the forms
    /// that match NOBODY is false, and false in the direction that matters: it hands an operator a
    /// correction that does not explain their refusal.
    ///
    /// ⛔ ASSERTED ON THE NEVER-MATCH CLAUSE ALONE, NOT THE WHOLE STRING. The sentence is ALLOWED to
    /// discuss typed hex — it must simply not do so inside the claim about what matches nobody, so
    /// splitting on the marker is what gives this test access to the claim it is actually making.
    #[cfg(feature = "gateway")]
    #[test]
    fn the_criterion_never_groups_typed_hex_with_the_forms_that_match_nobody() {
        assert!(
            buyer_pubkey_is_reachable(GENERATOR_X),
            "precondition: a HAND-ENTERED VALID key must be reachable, or the wording under test \
             would be true and this test asserts nothing"
        );
        let never_match_claim = USABLE_BUYER_ENTRY
            .split_once("matches nobody")
            .expect("the criterion must keep a never-match clause for this to assert against")
            .0;
        for token in ["hand", "typed", "invented"] {
            assert!(
                !never_match_claim.contains(token),
                "`{token}` appears inside the never-match claim, but `{GENERATOR_X}` is entered by \
                 hand in this file and IS reachable:\n{USABLE_BUYER_ENTRY}"
            );
        }
    }

    /// ⛔ SHAPE IS NOT SUFFICIENT, AND THESE FIXTURES ARE COMPUTED RATHER THAN EYEBALLED. Roughly
    /// half of all 64-hex values have no curve point, so "looks like a key" is a coin flip.
    /// ⚠ TWO OBVIOUS-LOOKING NEGATIVE CONTROLS ARE ACTUALLY VALID KEYS and must NOT be used here:
    /// x = 1, and `cafe01` zero-padded to 64 — both land ON the curve. A negative control chosen by
    /// eye is how a strict predicate gets a test that cannot fail.
    #[cfg(feature = "gateway")]
    #[test]
    fn a_wire_shaped_entry_with_no_curve_point_is_not_reachable() {
        for (entry, why) in [
            ("0123456789abcdef".repeat(4), "x is a quadratic non-residue: no y exists"),
            ("ff".repeat(32), "x is above the field modulus: not a field element at all"),
        ] {
            assert!(
                buyer_pubkey_is_wire_shaped(&entry),
                "precondition: `{entry}` must be SHAPE-valid, or this proves nothing about the \
                 curve check ({why})"
            );
            assert!(
                !buyer_pubkey_is_reachable(&entry),
                "{why}: `{entry}` can never be a buyer, so it is not a route in"
            );
        }
    }

    /// ⛔ EACH OF THESE FENCES EVERYONE AND MATCHES NOBODY. The allowlist is compared byte-for-byte
    /// against a pubkey that arrives as 64 lowercase hex characters, so an entry in any other form
    /// is not a narrow route in — it is no route at all, while reading to an operator like a seat
    /// that named a buyer. The capitalised case is the dangerous one: it is the right key.
    #[test]
    fn an_entry_that_can_never_match_a_wire_pubkey_is_not_wire_shaped() {
        for (entry, why) in [
            ("A1".repeat(32), "capitalised hex — the right key, and it still matches nobody"),
            ("a1".repeat(31), "too short"),
            ("a1".repeat(33), "too long"),
            (String::new(), "empty"),
            (format!("npub1{}", "q".repeat(58)), "bech32 npub rather than hex"),
            (format!(" {}", "a1".repeat(32)), "leading space, not trimmed at the match site"),
            ("g".repeat(64), "right length, not hex"),
        ] {
            assert!(
                !buyer_pubkey_is_wire_shaped(&entry),
                "{why}: `{entry}` cannot match a wire pubkey and must not be counted as a route in"
            );
        }
    }

    #[test]
    fn hook_preset_parses_round_trips_and_enforces_one_of_and_self_report_rules() {
        let base = "relay_url = 'r'\nmint_url = 'm'\nper_job_budget_sats = 1\ntotal_budget_sats = 2\n";
        let ok = format!(
            "{base}[agents.mine]\nhook = ['/bin/my-hook', '--x']\nfamily = 'claude-code'\nmodel = 'claude-opus-5'\n"
        );
        let config = parse_config_toml(&ok).expect("parse hook preset");
        let preset = config.agents.get("mine").expect("mine");
        assert!(preset.is_hook());
        assert!(preset.argv.is_empty());
        assert_eq!(preset.hook.as_deref(), Some(&["/bin/my-hook".to_owned(), "--x".to_owned()][..]));
        let serialized = toml::to_string_pretty(&config).expect("serialize");
        assert!(!serialized.contains("argv"), "an empty argv must not be written: {serialized}");
        assert_eq!(parse_config_toml(&serialized).expect("reparse"), config);

        // A hook named after a built-in derives its family; model alone is then enough.
        parse_config_toml(&format!("{base}[agents.claude]\nhook = ['h']\nmodel = 'm'\n"))
            .expect("built-in name supplies the family");

        for (body, why) in [
            ("hook = ['h']\nargv = ['a']\n", "both argv and hook"),
            ("family = 'codex'\n", "neither argv nor hook"),
            ("hook = 'h --x'\n", "shell-string hook"),
            ("hook = []\n", "empty hook argv"),
            ("argv = ['a']\nfamily = 'codex'\n", "family on an ACP preset"),
            ("argv = ['a']\nmodel = 'm'\n", "model on an ACP preset"),
            ("hook = ['h']\nfamily = 'nope'\n", "unknown family"),
            ("hook = ['h']\nmodel = 'm'\n", "model without a family"),
            ("hook = ['h']\nfamily = 'codex'\nmodel = '  '\n", "blank model"),
        ] {
            assert!(
                parse_config_toml(&format!("{base}[agents.mine]\n{body}")).is_err(),
                "{why} must be refused"
            );
        }
        assert!(
            parse_config_toml(&format!("{base}[agents.claude]\nhook = ['h']\nfamily = 'codex'\n")).is_err(),
            "a family contradicting a built-in name must be refused"
        );
    }

    #[test]
    fn agents_table_parses_round_trips_and_refuses_string_argv() {
        // The legacy `mint_url` filler also exercises the fold in `parse_config_toml`.
        let raw = "relay_url = 'r'\nmint_url = 'm'\n\
                   per_job_budget_sats = 1\ntotal_budget_sats = 2\n\
                   [agents.grok]\nargv = ['grok', 'agent', 'stdio']\n";
        let config = parse_config_toml(raw).expect("parse [agents]");
        assert_eq!(
            config.agents.get("grok").map(|p| p.argv.clone()),
            Some(vec!["grok".into(), "agent".into(), "stdio".into()])
        );

        let serialized = toml::to_string_pretty(&config).expect("serialize");
        let reloaded: MaxplayerConfig = toml::from_str(&serialized).expect("reparse");
        assert_eq!(reloaded, config);

        // Same no-shell rule as `agent_command`: a string argv is refused at parse.
        let shelly = "relay_url = 'r'\nmint_url = 'm'\n\
                      per_job_budget_sats = 1\ntotal_budget_sats = 2\n\
                      [agents.grok]\nargv = 'grok agent stdio'\n";
        assert!(parse_config_toml(shelly).is_err());

        // Absent table stays absent (config.toml stays clean).
        let bare = parse_config_toml(
            "relay_url = 'r'\nmint_url = 'm'\nper_job_budget_sats = 1\ntotal_budget_sats = 2\n",
        )
        .expect("parse bare");
        assert!(bare.agents.is_empty());
        assert!(!toml::to_string_pretty(&bare).expect("ser").contains("[agents"));
    }

    #[test]
    fn bootstrap_writes_defaults_key_and_wallet_dir() {
        let root = temp_home("fresh");
        let _ = fs::remove_dir_all(&root);
        let home = bootstrap(&root).expect("bootstrap");
        assert!(home.key_created);
        assert_eq!(home.config, MaxplayerConfig::default());
        assert!(home.root.join(CONFIG_FILE).is_file());
        assert!(home.key_path.is_file());
        assert!(home.wallet_dir.is_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&home.key_path)
                .expect("key metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
        let secret = read_secret_key_hex(&home).expect("read key");
        assert_eq!(secret.len(), 64);
    }

    #[test]
    fn bootstrap_is_idempotent_and_preserves_key() {
        let root = temp_home("idempotent");
        let _ = fs::remove_dir_all(&root);
        let first = bootstrap(&root).expect("first");
        let secret = read_secret_key_hex(&first).expect("secret");
        let second = bootstrap(&root).expect("second");
        assert!(!second.key_created);
        assert_eq!(read_secret_key_hex(&second).expect("secret again"), secret);
        assert_eq!(second.config, first.config);
    }

    // #473: the home and wallet CONTAINERS must be owner-only, so seller state (key, mint proofs,
    // config) is not readable by another local user on a shared host. Property of the product, not the
    // operator's umask.
    #[cfg(unix)]
    #[test]
    fn bootstrap_makes_home_and_wallet_dirs_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let root = temp_home("owner-only");
        let _ = fs::remove_dir_all(&root);
        let home = bootstrap(&root).expect("bootstrap");
        for dir in [&home.root, &home.wallet_dir] {
            let mode = fs::metadata(dir)
                .expect("dir metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(
                mode & 0o077,
                0,
                "{} must be owner-only (no group/world bits), got {mode:#o}",
                dir.display()
            );
        }
    }

    // The load-bearing (umask-independent) case: a seat created by an OLDER binary under a 0022 umask
    // is 0755, and re-bootstrapping must RE-CHMOD it owner-only rather than leaving the drift. Revert
    // `ensure_dir_owner_only` and this goes red regardless of the test host's umask.
    #[cfg(unix)]
    #[test]
    fn bootstrap_tightens_an_existing_too_open_home() {
        use std::os::unix::fs::PermissionsExt;
        let root = temp_home("tighten");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("mk root");
        fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).expect("loosen to 0755");
        let home = bootstrap(&root).expect("bootstrap tightens");
        let mode = fs::metadata(&home.root)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            mode & 0o077,
            0,
            "an existing too-open home must be tightened to 0700, got {mode:#o}"
        );
    }

    #[test]
    fn default_home_dir_honors_maxplayer_home() {
        let root = temp_home("env");
        // Safety: test process isolation — restore after.
        let previous = std::env::var_os("MAXPLAYER_HOME");
        unsafe { std::env::set_var("MAXPLAYER_HOME", &root) };
        let resolved = default_home_dir().expect("resolve");
        match previous {
            Some(value) => unsafe { std::env::set_var("MAXPLAYER_HOME", value) },
            None => unsafe { std::env::remove_var("MAXPLAYER_HOME") },
        }
        assert_eq!(resolved, root);
    }

    // Money hard-boot guard (mobee→maxplayer home migration). Pure over `default_home_under`, so it
    // exercises the real filesystem-existence logic without mutating the process `$HOME`.
    #[test]
    fn default_home_guard_refuses_when_only_old_home_exists() {
        let base = temp_home("migrate-old-only");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join(".mobee")).expect("mk ~/.mobee");
        // new (~/.maxplayer) absent, old (~/.mobee) present ⇒ MUST refuse (funds would be stranded).
        let err = default_home_under(&base).expect_err("must refuse when only ~/.mobee exists");
        assert!(
            matches!(err, HomeError::OldHomeNeedsMigration { .. }),
            "expected OldHomeNeedsMigration, got {err:?}"
        );
        // the refusal names the exact `mv` fix so the operator is not left going in circles.
        let msg = err.to_string();
        assert!(msg.contains("mv "), "refusal must print the mv fix: {msg}");
    }

    #[test]
    fn default_home_guard_does_not_false_positive() {
        // Fresh box: NEITHER dir ⇒ falls through to ~/.maxplayer (must not strand a brand-new user).
        let fresh = temp_home("migrate-fresh");
        let _ = fs::remove_dir_all(&fresh);
        assert_eq!(
            default_home_under(&fresh).expect("fresh box must resolve, not refuse"),
            fresh.join(".maxplayer")
        );
        // Already migrated (or normal): ~/.maxplayer present ⇒ OK even if a stale ~/.mobee lingers.
        let migrated = temp_home("migrate-done");
        let _ = fs::remove_dir_all(&migrated);
        fs::create_dir_all(migrated.join(".maxplayer")).expect("mk ~/.maxplayer");
        fs::create_dir_all(migrated.join(".mobee")).expect("mk stale ~/.mobee");
        assert_eq!(
            default_home_under(&migrated).expect("migrated home must resolve"),
            migrated.join(".maxplayer")
        );
    }

    #[cfg(unix)]
    #[test]
    fn bootstrap_rechmods_too_open_existing_key() {
        use std::os::unix::fs::PermissionsExt;

        let root = temp_home("open-key");
        let _ = fs::remove_dir_all(&root);
        let home = bootstrap(&root).expect("bootstrap");
        let secret = read_secret_key_hex(&home).expect("secret");

        let mut permissions = fs::metadata(&home.key_path)
            .expect("meta")
            .permissions();
        permissions.set_mode(0o644);
        fs::set_permissions(&home.key_path, permissions).expect("chmod 644");

        let again = bootstrap(&root).expect("re-bootstrap must re-chmod or refuse");
        let mode = fs::metadata(&again.key_path)
            .expect("meta")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(read_secret_key_hex(&again).expect("secret again"), secret);
    }

    #[test]
    fn bootstrap_migrates_dead_cashu_space_mint() {
        let root = temp_home("dead-mint");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("mkdir");
        let config_path = root.join(CONFIG_FILE);
        let stale = MaxplayerConfig {
            accepted_mints: vec![format!("https://{DEAD_TESTNUT_MINT_HOST}")],
            ..MaxplayerConfig::default()
        };
        write_config(&config_path, &stale).expect("write stale");
        let home = bootstrap(&root).expect("bootstrap migrates");
        assert_eq!(home.config.accepted_mints, vec![DEFAULT_MINT_URL.to_owned()]);
        let reloaded = load_config(&config_path).expect("reload");
        assert_eq!(reloaded.accepted_mints, vec![DEFAULT_MINT_URL.to_owned()]);
    }

    #[test]
    fn accepted_mints_default() {
        // Issue #378: a config that names no mint yields the shipped default — a single REAL minibits
        // mint (paired with allow_real_mints = true; see `default_allow_real_mints`).
        let config: MaxplayerConfig = toml::from_str(
            "relay_url = 'r'\nper_job_budget_sats = 1\n",
        )
        .expect("parse mint-less config");
        assert_eq!(config.accepted_mints, vec![DEFAULT_MINIBITS_MINT_URL.to_owned()]);
        assert_eq!(
            MaxplayerConfig::default().accepted_mints,
            vec![DEFAULT_MINIBITS_MINT_URL.to_owned()]
        );
    }

    #[test]
    fn documented_config_round_trips_and_warns_of_real_money() {
        // #376: the first-run config.toml carries `#` comments; they must not break parse, and the
        // file must round-trip to the exact default it serialized (comments are TOML comments).
        let rendered = documented_config_toml(&MaxplayerConfig::default()).expect("render documented");
        let reparsed = parse_config_toml(&rendered).expect("documented config must parse");
        assert_eq!(
            toml::to_string_pretty(&reparsed).expect("ser"),
            toml::to_string_pretty(&MaxplayerConfig::default()).expect("ser"),
            "documented first-run config must round-trip to the default"
        );
        assert!(rendered.contains("REAL sats"), "must warn the shipped defaults move real sats");
        assert!(rendered.contains("minibits"), "must name the real default mint");
        assert!(rendered.contains("Per-job spend cap"), "must document the per-job cap");
        // The commented [sandbox] onboarding template, including the Linux-vs-macOS runtime split.
        assert!(rendered.contains("[sandbox]"), "must carry the sandbox onboarding template");
        assert!(
            rendered.contains("runtime = \"runsc\""),
            "must show the Linux gVisor runtime line"
        );
        assert!(rendered.contains("macOS"), "must call out the macOS difference (omit runtime)");
        // The Proxy swap example: an operator meets `[[sandbox.mcp_tools]]` here first.
        assert!(
            rendered.contains("[[sandbox.mcp_tools]]"),
            "must show how to offer a vendor MCP server through the proxy"
        );
        assert!(
            rendered.contains("[[sandbox.held_tools]]"),
            "must show how to hold a vendor CLI in a holder container"
        );
    }

    #[test]
    fn the_onboarding_template_does_not_claim_the_probe_runs_on_the_host() {
        // The template told a docker operator that `doctor` and the pre-advertise probe "run on the
        // HOST" and therefore both pass while every job fails on auth. The probe half is FALSE:
        // `capability::probe_capabilities` renders every probe through
        // `seller_exec::probe_launch_argv`, so under a docker policy the probe launches INSIDE the
        // container and a missing contained credential FAILS it — the seat never advertises. A
        // render failure is fatal there rather than a bare-argv fallback, precisely so a capability
        // is never proven in the wrong environment
        // (`capability.rs`, and `a_docker_policy_probes_inside_the_container_and_never_bare_on_the_host`).
        //
        // `doctor` is the half that really does stay green: it runs no agent turn. Keeping the two
        // in one sentence taught operators to expect a seat that advertises and then fails every
        // job, which is the opposite of what a contained seat does.
        let rendered = documented_config_toml(&MaxplayerConfig::default()).expect("render documented");
        assert!(
            !rendered.contains("which run on the HOST"),
            "the template must not tell a docker operator the pre-advertise probe runs on the host"
        );
        assert!(
            rendered.contains("doctor"),
            "the template must still name the check that DOES stay green"
        );
    }

    /// The template is where a first-run operator meets `[sandbox]`, and a contained seat with an
    /// unlinked harness fails the pre-advertise probe and never advertises. Naming the step here is
    /// the difference between that and a silent non-advertising seat.
    #[test]
    fn the_onboarding_template_points_at_the_account_linking_step() {
        let rendered = documented_config_toml(&MaxplayerConfig::default()).expect("render documented");
        assert!(
            rendered.contains("3a. Link your model account"),
            "the template must name the account-linking section by its heading"
        );
        assert!(
            rendered.contains("docs/SELLER-QUICKSTART.md"),
            "the template must name the file that section lives in"
        );
    }

    // Seller fee stage 2a, addendum 1 §4: the automatic remittance's off switch. ON by default and
    // absent from a clean config; `false` in the file or via env turns the automatic attempt off; the
    // table has no key for the destination or the rate, so neither can be moved through it.
    #[test]
    fn platform_fee_auto_remit_defaults_on_and_the_switch_cannot_touch_rate_or_address() {
        assert!(default_auto_remit());
        let defaults = MaxplayerConfig::default();
        assert!(
            defaults.platform_fee.auto_remit,
            "automatic remittance is ON by default"
        );
        assert!(
            !toml::to_string_pretty(&defaults)
                .expect("ser")
                .contains("[platform_fee]"),
            "a default config carries no [platform_fee] section"
        );

        let absent = parse_config_toml("relay_url = 'r'\nper_job_budget_sats = 1\n")
            .expect("absent [platform_fee] parses");
        assert!(
            absent.platform_fee.auto_remit,
            "absent ⇒ ON: existing homes keep remitting"
        );

        let off = parse_config_toml(
            "relay_url = 'r'\nper_job_budget_sats = 1\n[platform_fee]\nauto_remit = false\n",
        )
        .expect("explicit off parses");
        assert!(!off.platform_fee.auto_remit);
        assert!(
            toml::to_string_pretty(&off)
                .expect("ser")
                .contains("[platform_fee]\nauto_remit = false"),
            "a non-default switch is serialized so it survives a rewrite"
        );

        let via_env = apply_env_layer(
            &MaxplayerConfig::default(),
            env(&[("MAXPLAYER_PLATFORM_FEE__AUTO_REMIT", "false")]),
        )
        .expect("env override parses");
        assert!(
            !via_env.platform_fee.auto_remit,
            "the env override turns it off"
        );
        let back_on = apply_env_layer(&off, env(&[("MAXPLAYER_PLATFORM_FEE__AUTO_REMIT", "true")]))
            .expect("env override parses");
        assert!(
            back_on.platform_fee.auto_remit,
            "and back on over a file that says off"
        );

        // No key for the destination or the rate: the switch cannot be turned into a redirect.
        for key in ["address", "destination", "fee_bps", "rate"] {
            let refused = parse_config_toml(&format!(
                "relay_url = 'r'\nper_job_budget_sats = 1\n[platform_fee]\n{key} = 1\n"
            ));
            assert!(
                refused.is_err(),
                "[platform_fee] {key} must be refused (deny_unknown_fields)"
            );
        }
        let malformed = apply_env_layer(
            &MaxplayerConfig::default(),
            env(&[("MAXPLAYER_PLATFORM_FEE__AUTO_REMIT", "sometimes")]),
        );
        assert!(malformed.is_err(), "a non-boolean refuses, never defaults");
    }

    #[test]
    fn shipped_defaults_are_real_money_and_the_fence_admits_them() {
        // #378 flipped fresh nodes real-money-capable. The whole default posture in one place; the
        // load-bearing part is that mint_allowed ADMITS the shipped default mint (it would REFUSE it
        // if allow_real_mints had stayed false, or if the mint reverted to testnut).
        let d = MaxplayerConfig::default();
        assert_eq!(d.accepted_mints, vec![DEFAULT_MINIBITS_MINT_URL.to_owned()]);
        assert!(d.allow_real_mints, "fresh nodes are real-money-capable by default");
        assert_eq!(d.per_job_budget_sats, 30_000);
        assert_eq!(default_slots(), 3, "seller default concurrency");
        assert!(
            mint_allowed(d.default_mint(), d.allow_real_mints),
            "the fence must admit the shipped default mint (breaks if either default reverts)"
        );
    }

    #[test]
    fn mint_allowed_admits_a_nostr_mint_under_the_same_real_mint_rule() {
        // x of the secp256k1 generator, a valid npub.
        let nostr = "nostr://npub10xlxvlhemja6c4dqv22uapctqupfhlxm9h8z3k2e72q4k9hcz7vqpkge6d";
        assert!(mint_allowed(nostr, true), "a well-formed nostr:// mint is a real mint");
        assert!(!mint_allowed(nostr, false), "and is refused without the real-mint opt-in");
        for bad in [
            "nostr://",
            "nostr://npub1notakey",
            "NOSTR://npub10xlxvlhemja6c4dqv22uapctqupfhlxm9h8z3k2e72q4k9hcz7vqpkge6d",
            "nostr://npub10xlxvlhemja6c4dqv22uapctqupfhlxm9h8z3k2e72q4k9hcz7vqpkge6d/v1",
        ] {
            assert!(!mint_allowed(bad, true), "{bad}");
        }
        assert!(mint_allowed("https://mint.example", true), "https unchanged");
    }

    #[test]
    fn legacy_mint_url_migrates() {
        // A legacy config carrying only the single `mint_url` loads as accepted_mints=[value].
        let root = temp_home("legacy-mint");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("mkdir");
        let config_path = root.join(CONFIG_FILE);
        fs::write(
            &config_path,
            "relay_url = 'r'\nmint_url = 'https://legacy.example'\n\
             per_job_budget_sats = 1\ntotal_budget_sats = 2\n",
        )
        .expect("write legacy");
        let config = load_config(&config_path).expect("load legacy");
        assert_eq!(
            config.accepted_mints,
            vec!["https://legacy.example".to_owned()]
        );
    }

    #[test]
    fn bootstrap_does_not_invent_profile() {
        let root = temp_home("no-profile");
        let _ = fs::remove_dir_all(&root);
        let home = bootstrap(&root).expect("bootstrap");
        assert!(home.config.profile.is_none());
        let raw = fs::read_to_string(home.root.join(CONFIG_FILE)).expect("read");
        assert!(
            !raw.contains("[profile]"),
            "fresh bootstrap must not invent [profile]: {raw}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn pre_upgrade_profile_without_about_provenance_still_parses() {
        let root = temp_home("profile-schema-backcompat");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("mkdir");
        let config_path = root.join(CONFIG_FILE);
        fs::write(
            &config_path,
            "relay_url = 'wss://relay.example'\n\
             [profile]\nname = 'legacy-name'\nabout = 'legacy about'\n",
        )
        .expect("write legacy profile config");
        let config = load_config(&config_path).expect("legacy profile parses");
        let profile = config.profile.expect("profile present");
        assert_eq!(profile.name.as_deref(), Some("legacy-name"));
        assert_eq!(profile.about.as_deref(), Some("legacy about"));
        assert_eq!(profile.about_generated, None);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn deprecated_buzz_table_remains_parse_tolerated_but_ignored() {
        let root = temp_home("buzz-schema-backcompat");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("mkdir");
        let config_path = root.join(CONFIG_FILE);
        fs::write(
            &config_path,
            "relay_url = 'wss://relay.example'\n\
             [buzz]\nrelay_url = 'wss://buzz.example'\nname = 'legacy-buzz'\n",
        )
        .expect("write legacy buzz config");
        let config = load_config(&config_path).expect("legacy buzz table parses");
        let buzz = config.buzz.expect("buzz table preserved");
        assert_eq!(buzz.relay_url, "wss://buzz.example");
        assert_eq!(buzz.name, "legacy-buzz");
        assert_eq!(buzz.heartbeat_secs, 30);
        let _ = fs::remove_dir_all(&root);
    }

    /// ⛔ AN ABSENT `container_delivery` MUST SURVIVE A REAL SAVE. Container delivery is the default
    /// for a docker seat, and the default is reachable only while the key stays out of the file. A
    /// `save_config` that wrote `container_delivery = false` for an unset switch would pin every
    /// docker seat to the host path on its next save, and the new default would reach nobody.
    ///
    /// Goes through `save_config` and `write_config` — `toml::to_string_pretty`, not the
    /// `toml::to_string` the `seller_exec` unit test uses — and then re-reads the file, so the
    /// guarantee is measured on the writer an operator's seat actually runs.
    ///
    /// RED ON REVERT: drop `skip_serializing_if = "Option::is_none"` from the field and this fails.
    #[test]
    fn an_unset_container_delivery_switch_is_never_written_back() {
        let root = temp_home("container-delivery-writeback");
        let _ = fs::remove_dir_all(&root);
        let mut home = bootstrap(&root).expect("bootstrap");

        // A docker seat that names the mode and nothing about delivery.
        save_config(&mut home, |config| {
            config.sandbox = Some(SandboxConfig {
                mode: SandboxMode::Docker,
                image: Some("maxplayer-sandbox:test".into()),
                ..Default::default()
            });
        })
        .expect("save");

        let raw = fs::read_to_string(home.root.join(CONFIG_FILE)).expect("read config.toml");
        assert!(
            raw.contains("mode = \"docker\""),
            "the fixture must really have written a docker seat: {raw}"
        );
        assert!(
            !raw.contains("container_delivery"),
            "an unset switch must leave no trace in config.toml: {raw}"
        );
        let on_disk = load_config(&home.root.join(CONFIG_FILE)).expect("reload file");
        let sandbox = on_disk.sandbox.expect("the [sandbox] section survived");
        assert_eq!(sandbox.container_delivery, None);
        assert!(
            sandbox.container_delivery_enabled(1000),
            "and the re-read config still resolves to the container path"
        );

        // The explicit opt-out, by contrast, is written and re-read.
        save_config(&mut home, |config| {
            if let Some(sandbox) = config.sandbox.as_mut() {
                sandbox.container_delivery = Some(false);
            }
        })
        .expect("save the opt-out");
        let raw = fs::read_to_string(home.root.join(CONFIG_FILE)).expect("read config.toml");
        assert!(raw.contains("container_delivery = false"), "{raw}");
        let on_disk = load_config(&home.root.join(CONFIG_FILE)).expect("reload file");
        let sandbox = on_disk.sandbox.expect("the [sandbox] section survived");
        assert_eq!(sandbox.container_delivery, Some(false));
        assert!(!sandbox.container_delivery_enabled(1000));

        let _ = fs::remove_dir_all(&root);
    }

    /// The root posture of the container-delivery default: an absent key is ON for a non-root
    /// container uid and OFF for uid 0; an explicit value wins under either uid; launcher mode is
    /// always off. RED ON REVERT: `unwrap_or(true)` made root + absent resolve to the container.
    #[test]
    fn container_delivery_default_depends_on_the_container_uid() {
        let absent = SandboxConfig { mode: SandboxMode::Docker, ..Default::default() };
        assert!(absent.container_delivery_enabled(1000));
        assert!(!absent.container_delivery_enabled(0), "root + absent ⇒ the host path");
        let on = SandboxConfig {
            mode: SandboxMode::Docker,
            container_delivery: Some(true),
            ..Default::default()
        };
        assert!(on.container_delivery_enabled(0), "root + true ⇒ the operator chose the container");
        assert!(on.container_delivery_enabled(1000));
        let off = SandboxConfig {
            mode: SandboxMode::Docker,
            container_delivery: Some(false),
            ..Default::default()
        };
        assert!(!off.container_delivery_enabled(0));
        assert!(!off.container_delivery_enabled(1000));
        let launcher = SandboxConfig {
            mode: SandboxMode::Launcher,
            container_delivery: Some(true),
            ..Default::default()
        };
        assert!(!launcher.container_delivery_enabled(1000));
    }

    #[test]
    fn save_and_reload_profile_round_trip() {
        let root = temp_home("profile-rt");
        let _ = fs::remove_dir_all(&root);
        let mut home = bootstrap(&root).expect("bootstrap");
        save_config(&mut home, |config| {
            config.profile = Some(ProfileConfig {
                name: Some("test-buyer".into()),
                about: Some("testnut only".into()),
                about_generated: None,
            });
        })
        .expect("save");
        home.config.profile = None;
        reload_config(&mut home).expect("reload");
        let profile = home.config.profile.expect("profile present");
        assert_eq!(profile.name.as_deref(), Some("test-buyer"));
        assert_eq!(profile.about.as_deref(), Some("testnut only"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn save_does_not_persist_env_override_values() {
        // A field whose value came only from a MAXPLAYER_* env override must stay runtime-only:
        // saving an UNRELATED field must not bake the env value into config.toml.
        let root = temp_home("save-env-noleak");
        let _ = fs::remove_dir_all(&root);
        let mut home = bootstrap(&root).expect("bootstrap");

        // Resolve an env override into the in-process config, as a live process would.
        let file_before = load_config(&home.root.join(CONFIG_FILE)).expect("file before");
        home.config = apply_env_layer(&file_before, env(&[("MAXPLAYER_RELAY_URL", "wss://from-env")]))
            .expect("env layer");
        assert_eq!(home.config.relay_url, "wss://from-env");

        // Save an unrelated field.
        save_config(&mut home, |config| {
            config.profile = Some(ProfileConfig {
                name: Some("buyer".into()),
                about: None,
                about_generated: None,
            });
        })
        .expect("save");

        // The env-origin relay_url is absent from the file; the explicit field is present.
        let raw = fs::read_to_string(home.root.join(CONFIG_FILE)).expect("read");
        assert!(
            !raw.contains("wss://from-env"),
            "env override leaked into config.toml: {raw}"
        );
        let on_disk = load_config(&home.root.join(CONFIG_FILE)).expect("reload file");
        assert_eq!(on_disk.relay_url, DEFAULT_RELAY_URL);
        assert_eq!(
            on_disk.profile.and_then(|profile| profile.name).as_deref(),
            Some("buyer")
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn shipped_default_relay_is_the_maxplayer_launch_relay() {
        // Revert-guard for the #375 flip: a fresh config (relay_url absent from the file) must
        // resolve to the maxplayer launch relay, not the previous default. Pins the VALUE so a bad
        // rebase onto the neighbouring DEFAULT_* const block reddens instead of silently restoring
        // the old relay URL.
        assert_eq!(default_relay_url(), "wss://relay.maxplayer.ai");
        assert_eq!(DEFAULT_RELAY_URL, "wss://relay.maxplayer.ai");
    }

    #[test]
    fn shipped_default_git_base_is_on_the_launch_relay() {
        // Revert-guard for the #390 repoint, and a coherence pin for #394: the default git base
        // must live on the SAME host the default relay_url announces to — the kind-30617 announce
        // seeds git on whatever relay ingests it, and the seed probe checks DEFAULT_RELAY_GIT_BASE.
        // Splitting the two hosts bricks every fresh seller at the seed probe.
        assert_eq!(DEFAULT_RELAY_GIT_BASE, "https://relay.maxplayer.ai/git");
        let relay_host = DEFAULT_RELAY_URL.trim_start_matches("wss://");
        assert!(
            DEFAULT_RELAY_GIT_BASE.contains(relay_host),
            "git base ({DEFAULT_RELAY_GIT_BASE}) must be on the default relay's host ({relay_host})"
        );
    }

    #[test]
    fn save_persists_explicitly_chosen_field() {
        // The guarantee is only that UNCHOSEN env values do not leak. A value the caller
        // explicitly saves is persisted even when an env var also covers that field.
        let root = temp_home("save-explicit");
        let _ = fs::remove_dir_all(&root);
        let mut home = bootstrap(&root).expect("bootstrap");

        let file_before = load_config(&home.root.join(CONFIG_FILE)).expect("file before");
        home.config = apply_env_layer(&file_before, env(&[("MAXPLAYER_RELAY_URL", "wss://from-env")]))
            .expect("env layer");

        save_config(&mut home, |config| {
            config.relay_url = "wss://chosen".into();
        })
        .expect("save");

        let on_disk = load_config(&home.root.join(CONFIG_FILE)).expect("reload file");
        assert_eq!(
            on_disk.relay_url, "wss://chosen",
            "an explicitly chosen value is persisted"
        );
        assert_ne!(
            on_disk.relay_url, "wss://from-env",
            "the persisted value is the caller's choice, not the env override"
        );
        let _ = fs::remove_dir_all(&root);
    }

    fn env(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn reviewer_defaults_bootstrap_and_reload_from_disk() {
        let dir = tempfile::tempdir().unwrap();
        let mut home = bootstrap(dir.path()).expect("fresh home with review defaults");
        assert!(home.config.review.seller_offer);
        assert!(home.config.review.buyer_delivery);
        assert_eq!(home.config.review.reviewers.get(DEFAULT_RELAY_URL).unwrap(),
                   crate::review::DEFAULT_REVIEWER_PUBKEY);
        assert_eq!(
            home.config.review.reviewers.get(DEFAULT_RELAY_URL),
            home.config.privacy.service_pubkey.as_ref(),
            "fresh private jobs must use the same service and reviewer identity"
        );
        #[cfg(feature = "gateway")]
        assert_eq!(DEFAULT_PRIVACY_SERVICE_PUBKEY,
                   maxplayer_private_protocol::DEFAULT_SERVICE_PUBKEY);
        reload_config(&mut home).expect("reload written config including literal URL");
        assert_eq!(home.config.review, crate::review::ReviewConfig::default());
    }

    #[test]
    fn reviewer_url_keys_survive_disk_and_environment_layers() {
        let dir = tempfile::tempdir().unwrap();
        let url = "wss://reviews.example:7443/relay.v1";
        let key = "ab".repeat(32);
        fs::write(dir.path().join(CONFIG_FILE), format!(
            "[review]\nseller_offer = false\n[review.reviewers]\n\"{url}\" = \"{key}\"\n"
        )).unwrap();
        let mut home = bootstrap(dir.path()).expect("load reviewer URL from disk");
        assert_eq!(home.config.review.reviewers.len(), 1);
        assert_eq!(home.config.review.reviewers.get(url), Some(&key));
        assert!(!home.config.review.seller_offer);
        let resolved = apply_env_layer(&home.config, env(&[
            ("MAXPLAYER_REVIEW__TIMEOUT_SECONDS", "45"),
            ("MAXPLAYER_RELAY_URL", url),
        ])).expect("overlay without interpreting URL as a field path");
        assert_eq!(resolved.review.reviewers, home.config.review.reviewers);
        assert_eq!(resolved.review.timeout_seconds, 45);
        assert_eq!(resolved.relay_url, url);
        reload_config(&mut home).expect("reload explicit reviewer");
        assert_eq!(home.config.review.reviewers.get(url), Some(&key));
    }

    #[test]
    fn reviewer_explicit_empty_and_disabled_config_remain_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let raw = "[review]\nseller_offer = false\nbuyer_delivery = false\n[review.reviewers]\n";
        fs::write(dir.path().join(CONFIG_FILE), raw).unwrap();
        let home = bootstrap(dir.path()).unwrap();
        assert!(home.config.review.reviewers.is_empty());
        assert!(!home.config.review.seller_offer);
        assert!(!home.config.review.buyer_delivery);
        assert_eq!(fs::read_to_string(dir.path().join(CONFIG_FILE)).unwrap(), raw);
    }

    #[test]
    fn reviewer_omitted_defaults_do_not_trust_custom_relays() {
        let file = parse_config_toml("relay_url = 'wss://other.example'\n").unwrap();
        let resolved = apply_env_layer(&file, HashMap::new()).unwrap();
        assert_eq!(resolved.review, crate::review::ReviewConfig::default());
        assert!(!resolved.review.reviewers.contains_key(&resolved.relay_url));
    }

    #[test]
    fn env_layer_wins_over_file_and_defaults() {
        // FILE layer overrides defaults for one field; DEFAULT stands for another; ENV then wins
        // over both — across a scalar, a numeric, and a list (incl. the legacy-folded mint list).
        let file = parse_config_toml(
            "relay_url = 'wss://from-file'\nper_job_budget_sats = 50\n\
             accepted_mints = ['https://file-mint']\n",
        )
        .expect("file layer");
        // Sanity: defaults<file already merged by the file parse.
        assert_eq!(file.relay_url, "wss://from-file"); // file over default
        assert!(file.allow_real_mints); // default stands (file did not set it)

        let resolved = apply_env_layer(
            &file,
            env(&[
                ("MAXPLAYER_RELAY_URL", "wss://from-env"),
                ("MAXPLAYER_PER_JOB_BUDGET_SATS", "7"),
                ("MAXPLAYER_ACCEPTED_MINTS", "https://env-a,https://env-b"),
            ]),
        )
        .expect("env layer");

        assert_eq!(resolved.relay_url, "wss://from-env"); // env over file
        assert_eq!(resolved.per_job_budget_sats, 7); // env over file
        assert_eq!(
            resolved.accepted_mints,
            vec!["https://env-a".to_owned(), "https://env-b".to_owned()]
        ); // env list over file list
        assert!(resolved.allow_real_mints); // untouched default survives
    }

    #[test]
    fn env_layer_overrides_nested_field() {
        let base = MaxplayerConfig::default();
        let resolved = apply_env_layer(
            &base,
            env(&[("MAXPLAYER_SELLER_HEARTBEAT__INTERVAL_SECS", "42")]),
        )
        .expect("nested env");
        assert_eq!(resolved.seller_heartbeat.interval_secs, 42);
        assert!(resolved.seller_heartbeat.enabled); // sibling default preserved
    }

    #[test]
    fn env_layer_refuses_malformed_value_naming_the_key() {
        let error = apply_env_layer(
            &MaxplayerConfig::default(),
            env(&[("MAXPLAYER_PER_JOB_BUDGET_SATS", "not-a-number")]),
        )
        .expect_err("malformed env must refuse");
        let message = error.to_string();
        assert!(
            message.contains("per_job_budget_sats"),
            "error must name the offending key: {message}"
        );
    }

    #[test]
    fn env_layer_refuses_unknown_variable() {
        // A MAXPLAYER_-prefixed var that is neither a field nor a reserved seam fails closed, and the
        // refusal names the VARIABLE the operator set (not just the derived field) plus the rule.
        let message = apply_env_layer(
            &MaxplayerConfig::default(),
            env(&[("MAXPLAYER_NO_SUCH_FIELD", "x")]),
        )
        .expect_err("unknown env must refuse")
        .to_string();
        assert!(message.contains("environment"), "names the layer: {message}");
        assert!(
            message.contains("MAXPLAYER_NO_SUCH_FIELD"),
            "names the actual variable, not just the derived field: {message}"
        );
        assert!(
            message.contains("reserved"),
            "states the reserved-namespace rule: {message}"
        );
        assert!(
            message.contains("MAXPLAYER_SELLER__RATE_SATS"),
            "shows the `__` nesting form: {message}"
        );
    }

    #[test]
    fn env_layer_refusal_names_the_single_underscore_footgun() {
        // The issue's case: an operator means the nested `sandbox.ro_paths` but writes a single `_`, so
        // the crate reads an unknown top-level field `sandbox_ro_paths`. The refusal must name THEIR
        // variable and the `_` vs `__` fix — not leave them staring at a derived field they never typed.
        let message = apply_env_layer(
            &MaxplayerConfig::default(),
            env(&[("MAXPLAYER_SANDBOX_RO_PATHS", "/x")]),
        )
        .expect_err("single-underscore nesting must refuse")
        .to_string();
        assert!(
            message.contains("MAXPLAYER_SANDBOX_RO_PATHS"),
            "names the operator's variable: {message}"
        );
        assert!(
            message.contains("double underscore") && message.contains("single '_'"),
            "explains the `_` vs `__` nesting fix: {message}"
        );
    }

    #[test]
    fn env_layer_refusal_names_a_nested_variable() {
        // A genuinely nested unknown (`seller.bogus`) resolves back to its full `__` variable, not the
        // bare leaf `bogus` the crate reports "for key `seller`".
        let message = apply_env_layer(
            &MaxplayerConfig::default(),
            env(&[("MAXPLAYER_SELLER__BOGUS", "x")]),
        )
        .expect_err("unknown nested env must refuse")
        .to_string();
        assert!(
            message.contains("MAXPLAYER_SELLER__BOGUS"),
            "names the full nested variable: {message}"
        );
    }

    #[test]
    fn env_layer_refusal_names_only_the_offender_beside_valid_vars() {
        // With a valid variable set alongside the unknown one, only the unknown is named — the leaf
        // match must not misattribute the refusal to a well-formed neighbour.
        let message = apply_env_layer(
            &MaxplayerConfig::default(),
            env(&[
                ("MAXPLAYER_RELAY_URL", "wss://valid"),
                ("MAXPLAYER_SANDBOX_RO_PATHS", "/x"),
            ]),
        )
        .expect_err("unknown env beside a valid one must still refuse")
        .to_string();
        assert!(
            message.contains("MAXPLAYER_SANDBOX_RO_PATHS"),
            "names the offender: {message}"
        );
        assert!(
            !message.contains("variable MAXPLAYER_RELAY_URL"),
            "must not blame the valid neighbour: {message}"
        );
    }

    #[test]
    fn reserved_env_seams_never_reach_the_config_layer() {
        // MAXPLAYER_HOME (and the daemon test seams) map to no field; excluding them is what keeps
        // resolution from refusing when they are set. The filtered map must drop them.
        let raw = env(&[
            ("MAXPLAYER_HOME", "/tmp/x"),
            ("MAXPLAYER_VERBOSE", "1"),
            ("MAXPLAYER_HEARTBEAT_INTERVAL_SECS", "9"),
            ("MAXPLAYER_RELAY_URL", "wss://kept"),
        ]);
        let kept: HashMap<String, String> = raw
            .into_iter()
            .filter(|(key, _)| key.starts_with("MAXPLAYER_") && !RESERVED_ENV_VARS.contains(&key.as_str()))
            .collect();
        assert_eq!(kept.len(), 1);
        assert!(kept.contains_key("MAXPLAYER_RELAY_URL"));
        // And resolution succeeds precisely because the reserved seams were dropped.
        let resolved = apply_env_layer(&MaxplayerConfig::default(), kept).expect("resolve");
        assert_eq!(resolved.relay_url, "wss://kept");
    }

    /// A `maxplayer` command run inside a hook inherits what the daemon set for the hook: each of
    /// those variables must be reserved, or that command refuses to resolve its config.
    #[cfg(feature = "wallet")]
    #[test]
    fn every_variable_the_daemon_gives_a_hook_is_reserved() {
        for name in [crate::hook::HOOK_VERSION_ENV, crate::hook::HOOK_RUN_ENV] {
            assert!(RESERVED_ENV_VARS.contains(&name), "{name} is not reserved");
        }
    }

    /// `maxplayer webhook --secret-env MAXPLAYER_WEBHOOK_SECRET`: exporting the secret must not make
    /// the same command refuse it as an unknown config field.
    #[cfg(feature = "wallet")]
    #[test]
    fn the_webhook_secret_variable_is_reserved() {
        assert!(RESERVED_ENV_VARS.contains(&crate::webhook::SECRET_ENV));
        assert!(RESERVED_ENV_VARS.contains(&crate::webhook::TOKEN_ENV));
        assert!(RESERVED_ENV_VARS.contains(&crate::webhook::HEADER_ENV));
    }

    #[test]
    fn unknown_toml_field_refuses() {
        let error = parse_config_toml(
            "relay_url = 'r'\nper_job_budget_sats = 1\ntotal_budget_sats = 2\nbogus_field = 5\n",
        )
        .expect_err("unknown TOML field must refuse");
        let message = error.to_string();
        assert!(message.contains("config.toml"), "names the layer: {message}");
        assert!(message.contains("bogus_field"), "names the key: {message}");
    }

    #[test]
    fn codex_subscription_config_parses_under_the_docker_sandbox() {
        let config = parse_config_toml(
            r#"
            relay_url = "wss://relay.example"
            per_job_budget_sats = 1

            [sandbox]
            mode = "docker"

            [sandbox.codex_chatgpt]
            auth_file = "/srv/maxplayer-codex/auth.json"
            "#,
        )
        .expect("the Codex ChatGPT table must parse");

        let codex = config
            .sandbox
            .expect("sandbox")
            .codex_chatgpt
            .expect("Codex ChatGPT config");
        assert_eq!(codex.auth_file, PathBuf::from("/srv/maxplayer-codex/auth.json"));
    }

    #[test]
    fn sandbox_launcher_empty_argv_error_names_sandbox_field_not_agent_command() {
        // #381: an empty `[sandbox] launcher = []` must not misdirect debugging toward
        // `agent_command` — the shared argv validator's message must be field-agnostic and
        // let the per-call-site path (which `toml` already attaches) do the naming.
        let message = parse_config_toml("[sandbox]\nlauncher = []\n")
            .expect_err("empty sandbox.launcher must refuse")
            .to_string();
        assert!(
            message.contains("sandbox.launcher"),
            "names the actual field that failed: {message}"
        );
        assert!(
            !message.contains("agent_command"),
            "must not misdirect toward agent_command: {message}"
        );

        // The bare-string variant of the same field must get the same treatment.
        let string_message = parse_config_toml("[sandbox]\nlauncher = 'x'\n")
            .expect_err("string sandbox.launcher must refuse")
            .to_string();
        assert!(
            string_message.contains("sandbox.launcher"),
            "names the actual field that failed: {string_message}"
        );
        assert!(
            !string_message.contains("agent_command"),
            "must not misdirect toward agent_command: {string_message}"
        );

        // Guard the OTHER direction: `agent_command` itself must still be named when IT is
        // the field that actually failed (regression guard for the shared deserializer).
        let seller_message = parse_config_toml(
            "[seller]\nagent_command = []\nrate_sats = 1\ngit_remote = 'https://relay.example/git/x/y.git'\n",
        )
        .expect_err("empty seller.agent_command must refuse")
        .to_string();
        assert!(
            seller_message.contains("seller.agent_command"),
            "still names agent_command when it's the actual offender: {seller_message}"
        );
    }

    #[test]
    fn env_only_boots_buyer_and_seller_without_a_file() {
        // File-less container: defaults alone already boot a BUYER (mint, relay, budget caps).
        let buyer = apply_env_layer(&MaxplayerConfig::default(), HashMap::new()).expect("buyer");
        assert!(!buyer.relay_url.is_empty());
        assert!(!buyer.default_mint().is_empty());
        assert!(buyer.per_job_budget_sats > 0);
        assert!(buyer.seller.is_none());

        // A SELLER needs only the seller table's required fields via env.
        let seller = apply_env_layer(
            &MaxplayerConfig::default(),
            env(&[
                ("MAXPLAYER_SELLER__AGENT_COMMAND", "claude,--headless"),
                ("MAXPLAYER_SELLER__RATE_SATS", "3"),
                ("MAXPLAYER_SELLER__GIT_REMOTE", "https://relay.example/git/x/y.git"),
            ]),
        )
        .expect("seller boots from env alone");
        let seller_cfg = seller.seller.expect("seller table present");
        assert_eq!(
            seller_cfg.agent_command,
            vec!["claude".to_owned(), "--headless".to_owned()]
        );
        assert_eq!(seller_cfg.rate_sats, 3);
        assert_eq!(seller_cfg.git_remote, "https://relay.example/git/x/y.git");
    }

    #[test]
    fn blocked_sellers_validate_file_and_environment_layers() {
        let seller = "79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798";
        let config =
            parse_config_toml(&format!("[buyer]\nblocked_sellers = [\"{seller}\"]\n")).unwrap();
        assert_eq!(config.buyer.blocked_sellers, vec![seller]);
        assert_eq!(
            apply_env_layer(&config, HashMap::new())
                .unwrap()
                .buyer
                .blocked_sellers,
            vec![seller]
        );
        let mut env = HashMap::new();
        env.insert(
            "MAXPLAYER_BUYER__BLOCKED_SELLERS".into(),
            format!("{seller},{seller}"),
        );
        assert_eq!(
            apply_env_layer(&MaxplayerConfig::default(), env)
                .unwrap()
                .buyer
                .blocked_sellers,
            vec![seller, seller]
        );
        let mut env = HashMap::new();
        env.insert(
            "MAXPLAYER_BUYER__BLOCKED_SELLERS".into(),
            "not-an-identity".into(),
        );
        assert!(
            apply_env_layer(&config, env)
                .unwrap_err()
                .to_string()
                .contains("buyer.blocked_sellers")
        );
        assert!(
            parse_config_toml("[buyer]\nblocked_sellers = []")
                .unwrap()
                .buyer
                .blocked_sellers
                .is_empty()
        );
        assert!(
            parse_config_toml("")
                .unwrap()
                .buyer
                .blocked_sellers
                .is_empty()
        );
    }

    /// `[trade]` defaults (serve on, no relays), is never written while default, and every key is
    /// reachable through the environment (`MAXPLAYER_TRADE__SERVE=false` is the documented off
    /// switch).
    #[test]
    fn trade_table_defaults_and_env_overrides() {
        let config = MaxplayerConfig::default();
        assert!(config.trade.serve);
        assert!(config.trade.relays.is_empty() && config.trade.mint_relays.is_empty());
        assert!(!toml::to_string(&config).unwrap().contains("[trade]"));
        let config = apply_env_layer(
            &MaxplayerConfig::default(),
            env(&[
                ("MAXPLAYER_TRADE__SERVE", "false"),
                ("MAXPLAYER_TRADE__RELAYS", "wss://a.example,wss://b.example"),
                ("MAXPLAYER_TRADE__MINT_RELAYS", "wss://m.example"),
            ]),
        )
        .expect("trade env");
        assert!(!config.trade.serve);
        assert_eq!(config.trade.relays, vec!["wss://a.example", "wss://b.example"]);
        assert_eq!(config.trade.mint_relays, vec!["wss://m.example"]);
        assert!(!parse_config_toml("[trade]\nserve = false\n").unwrap().trade.serve);
        assert!(parse_config_toml("[trade]\nbogus = 1\n").is_err());
    }

    /// `auto_update`: off when absent and never written while off (an older maxplayer refuses a
    /// config with a field it does not know); on survives a write, a reload and the environment.
    #[test]
    fn auto_update_is_off_by_default_and_round_trips() {
        let config = MaxplayerConfig::default();
        assert!(!config.auto_update);
        assert!(
            !documented_config_toml(&config)
                .unwrap()
                .contains("auto_update")
        );
        assert!(!parse_config_toml("").unwrap().auto_update);

        let on = MaxplayerConfig {
            auto_update: true,
            ..MaxplayerConfig::default()
        };
        let written = toml::to_string_pretty(&on).unwrap();
        assert!(written.contains("\nauto_update = true\n"), "{written}");
        assert_eq!(parse_config_toml(&written).unwrap(), on);

        let from_env = |value| {
            apply_env_layer(
                &MaxplayerConfig::default(),
                env(&[("MAXPLAYER_AUTO_UPDATE", value)]),
            )
        };
        assert!(from_env("true").unwrap().auto_update);
        assert!(!from_env("false").unwrap().auto_update);
        assert!(from_env("sometimes").is_err());
        assert!(!from_env("true").unwrap().auto_update_rc);

        let rc = MaxplayerConfig {
            auto_update_rc: true,
            ..on
        };
        let written = toml::to_string_pretty(&rc).unwrap();
        assert!(written.contains("\nauto_update_rc = true\n"), "{written}");
        assert_eq!(parse_config_toml(&written).unwrap(), rc);
        let rc_env = env(&[("MAXPLAYER_AUTO_UPDATE_RC", "true")]);
        let config = apply_env_layer(&MaxplayerConfig::default(), rc_env).unwrap();
        assert!(config.auto_update_rc && !config.auto_update);
    }

    #[test]
    fn only_a_docker_image_the_operator_chose_is_a_custom_image() {
        let image = |text: &str| {
            let config = parse_config_toml(text).unwrap();
            config.sandbox.unwrap().custom_image().map(str::to_owned)
        };
        assert_eq!(
            image("[sandbox]\nmode = \"docker\"\nimage = \"x:1\"\n").as_deref(),
            Some("x:1")
        );
        assert_eq!(image("[sandbox]\nmode = \"docker\"\n"), None);
        assert_eq!(
            image("[sandbox]\nmode = \"launcher\"\nimage = \"x:1\"\n"),
            None
        );
    }

    /// `[reports] auto` (docs/specs/maxplayer-report.md §5): `ask` when absent, never written while
    /// default, the three values parse from the file and the environment, and anything else refuses.
    #[test]
    fn reports_auto_defaults_to_ask_and_parses_every_value() {
        let config = MaxplayerConfig::default();
        assert_eq!(config.reports.auto, ReportsAuto::Ask);
        assert!(!toml::to_string(&config).unwrap().contains("reports"));
        for (raw, want) in [
            ("ask", ReportsAuto::Ask),
            ("always", ReportsAuto::Always),
            ("never", ReportsAuto::Never),
        ] {
            let parsed = parse_config_toml(&format!("[reports]\nauto = \"{raw}\"\n")).unwrap();
            assert_eq!(parsed.reports.auto, want, "{raw}");
            let from_env = apply_env_layer(
                &MaxplayerConfig::default(),
                env(&[("MAXPLAYER_REPORTS__AUTO", raw)]),
            )
            .expect("reports env");
            assert_eq!(from_env.reports.auto, want, "env {raw}");
        }
        let mut never = MaxplayerConfig::default();
        never.reports.auto = ReportsAuto::Never;
        let written = toml::to_string(&never).unwrap();
        assert!(written.contains("[reports]"), "{written}");
        assert_eq!(
            parse_config_toml(&written).unwrap().reports.auto,
            ReportsAuto::Never
        );
        assert!(parse_config_toml("[reports]\nauto = \"sometimes\"\n").is_err());
        assert!(parse_config_toml("[reports]\nbogus = 1\n").is_err());
    }

    /// `[reports] send_on_error` (docs/specs/maxplayer-report.md §12.1): `false` when absent and
    /// never written while false, so an existing config round-trips byte for byte; `true` survives a
    /// write and a reload, parses from the environment, and `auto = "never"` wins over it.
    #[test]
    fn reports_send_on_error_is_off_by_default_and_round_trips() {
        let config = MaxplayerConfig::default();
        assert!(!config.reports.send_on_error);
        assert!(!config.reports.sends_on_error());
        let written = toml::to_string(&config).unwrap();
        assert!(!written.contains("send_on_error"), "{written}");
        assert!(!written.contains("reports"), "{written}");

        // An existing `[reports] auto = "always"` file is written back without the new key.
        let always = parse_config_toml("[reports]\nauto = \"always\"\n").unwrap();
        assert!(!always.reports.send_on_error);
        let rewritten = toml::to_string(&always).unwrap();
        assert!(!rewritten.contains("send_on_error"), "{rewritten}");
        assert_eq!(parse_config_toml(&rewritten).unwrap(), always);

        // Through the real file writer and loader.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CONFIG_FILE);
        let mut on = MaxplayerConfig::default();
        on.reports.send_on_error = true;
        write_config(&path, &on).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("send_on_error = true"), "{text}");
        let loaded = load_config(&path).unwrap();
        assert!(loaded.reports.send_on_error && loaded.reports.sends_on_error());
        assert_eq!(loaded.reports, on.reports);
        on.reports.send_on_error = false;
        write_config(&path, &on).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("send_on_error"), "{text}");
        assert_eq!(
            load_config(&path).unwrap().reports,
            ReportsConfig::default()
        );

        let from_env = apply_env_layer(
            &MaxplayerConfig::default(),
            env(&[("MAXPLAYER_REPORTS__SEND_ON_ERROR", "true")]),
        )
        .expect("send_on_error env");
        assert!(from_env.reports.send_on_error);

        let never =
            parse_config_toml("[reports]\nauto = \"never\"\nsend_on_error = true\n").unwrap();
        assert!(never.reports.send_on_error);
        assert!(!never.reports.sends_on_error(), "auto = never wins");
        assert!(parse_config_toml("[reports]\nsend_on_error = \"yes\"\n").is_err());
    }

    #[test]
    fn hop_fee_buffer_multiplier_defaults_to_two_and_zero_is_exact() {
        assert_eq!(default_hop_fee_buffer_multiplier(), 2);
        assert_eq!(
            MaxplayerConfig::default().buyer.hop_fee_buffer_multiplier,
            2
        );

        let absent = parse_config_toml("relay_url = 'r'\nper_job_budget_sats = 1\n")
            .expect("absent [buyer] parses");
        assert_eq!(absent.buyer.hop_fee_buffer_multiplier, 2);
        assert!(
            !toml::to_string_pretty(&absent)
                .expect("ser")
                .contains("[buyer]"),
            "default multiplier must not invent a [buyer] section"
        );

        let zero = parse_config_toml(
            "relay_url = 'r'\nper_job_budget_sats = 1\n[buyer]\nhop_fee_buffer_multiplier = 0\n",
        )
        .expect("zero multiplier parses");
        assert_eq!(zero.buyer.hop_fee_buffer_multiplier, 0);
        assert!(
            toml::to_string_pretty(&zero)
                .expect("ser")
                .contains("hop_fee_buffer_multiplier = 0"),
            "a non-default multiplier must serialize so an operator can see it"
        );

        let empty_table = parse_config_toml("relay_url = 'r'\nper_job_budget_sats = 1\n[buyer]\n")
            .expect("empty [buyer] parses");
        assert_eq!(empty_table.buyer.hop_fee_buffer_multiplier, 2);

        let from_env = apply_env_layer(
            &MaxplayerConfig::default(),
            env(&[("MAXPLAYER_BUYER__HOP_FEE_BUFFER_MULTIPLIER", "0")]),
        )
        .expect("nested env");
        assert_eq!(from_env.buyer.hop_fee_buffer_multiplier, 0);
    }

    // ---- endpoint_args config compatibility ------------------------------------------------------
    //
    // This field changed shape (one string -> a list). Every live seat's config still spells it
    // `endpoint_arg = "--endpoint"`, and `FileCredential` is `deny_unknown_fields` with no defaults,
    // so a rename that did not keep the old spelling parsing would refuse to load a config that
    // worked yesterday — presenting as a seat that will not boot.
    #[test]
    fn the_old_single_string_endpoint_arg_spelling_still_parses() {
        let old = r#"
            path = "/home/seller/.config/cursor/auth.json"
            field = "accessToken"
            env = "CURSOR_AUTH_TOKEN"
            upstream = "https://api2.cursor.sh"
            endpoint_arg = "--endpoint"
        "#;
        let cred: super::FileCredential = toml::from_str(old).expect("the old spelling must parse");
        assert_eq!(cred.endpoint_args, vec!["--endpoint".to_owned()]);
    }

    // BACK-COMPAT FOR PERSISTED CONFIG: a credential block written before `legs` existed parses
    // unchanged — the field is optional and defaults empty, and no existing field changed shape.
    // This is the config half of "the length-1 case behaves exactly as before".
    #[test]
    fn a_file_credential_without_legs_parses_unchanged() {
        let old = r#"
            path = "/home/seller/.config/cursor/auth.json"
            field = "accessToken"
            env = "CURSOR_AUTH_TOKEN"
            upstream = "https://api2.cursor.sh"
            endpoint_args = ["--endpoint"]
        "#;
        let cred: super::FileCredential =
            toml::from_str(old).expect("a pre-legs credential block must parse unchanged");
        assert!(cred.legs.is_empty(), "absent legs must default to empty, never error");
    }

    #[test]
    fn a_credential_leg_parses_with_its_own_flags_and_upstream() {
        let with_leg = r#"
            path = "/home/seller/.config/cursor/auth.json"
            field = "accessToken"
            env = "CURSOR_AUTH_TOKEN"
            upstream = "https://api2.cursor.sh"
            endpoint_args = ["--endpoint"]

            [[legs]]
            endpoint_args = ["--agent-endpoint"]
            upstream = "https://agentn.global.api5.cursor.sh"
        "#;
        let cred: super::FileCredential =
            toml::from_str(with_leg).expect("a credential with one leg must parse");
        assert_eq!(cred.legs.len(), 1);
        assert_eq!(cred.legs[0].endpoint_args, vec!["--agent-endpoint".to_owned()]);
        assert_eq!(cred.legs[0].upstream, "https://agentn.global.api5.cursor.sh");
    }

    // ---- [[sandbox.mcp_tools]] — the Proxy swap route's config surface ---------------------------

    #[test]
    fn an_mcp_tool_parses_and_defaults_to_the_stdio_bridge() {
        let config = parse_config_toml(
            r#"
            relay_url = "r"
            per_job_budget_sats = 1
            [sandbox]
            mode = "docker"
            [[sandbox.mcp_tools]]
            name = "github"
            url = "https://api.githubcopilot.com/mcp/"
            credential = { path = "/home/seller/.config/maxplayer/github-mcp.json", field = "token" }
            "#,
        )
        .expect("a proxied MCP tool must parse");
        let sandbox = config.sandbox.expect("[sandbox] present");
        assert_eq!(sandbox.mcp_tools.len(), 1);
        let tool = &sandbox.mcp_tools[0];
        assert_eq!(tool.name, "github");
        assert_eq!(tool.url, "https://api.githubcopilot.com/mcp/");
        assert_eq!(
            tool.credential.path,
            PathBuf::from("/home/seller/.config/maxplayer/github-mcp.json")
        );
        assert_eq!(tool.credential.field, "token");
        assert_eq!(tool.transport, McpToolTransport::Stdio, "omitted transport is the bridge");
    }

    #[test]
    fn an_mcp_tool_can_select_the_http_transport() {
        let tool: McpToolConfig = toml::from_str(
            r#"
            name = "github"
            url = "https://api.githubcopilot.com/mcp/"
            transport = "http"
            [credential]
            path = "/abs/github-mcp.json"
            field = "token"
            "#,
        )
        .expect("the http transport must parse");
        assert_eq!(tool.transport, McpToolTransport::Http);
    }

    // A misspelled key must be a config error, not a tool that never appears. Both tables are
    // `deny_unknown_fields`.
    #[test]
    fn an_mcp_tool_with_an_unknown_key_is_refused() {
        for (label, body) in [
            (
                "top-level typo",
                r#"
                name = "github"
                url = "https://api.githubcopilot.com/mcp/"
                credentials = { path = "/abs/x.json", field = "token" }
                "#,
            ),
            (
                "credential typo",
                r#"
                name = "github"
                url = "https://api.githubcopilot.com/mcp/"
                credential = { path = "/abs/x.json", feild = "token" }
                "#,
            ),
        ] {
            let error = toml::from_str::<McpToolConfig>(body)
                .expect_err(&format!("{label}: an unknown key must be refused"));
            assert!(
                error.to_string().contains("unknown field"),
                "{label}: the error must name the unknown field, got: {error}"
            );
        }
    }

    // A `[sandbox]` written before this field existed parses to an empty list, so no seat changes
    // behaviour on upgrade.
    #[test]
    fn a_sandbox_without_mcp_tools_parses_to_none_offered() {
        let config = parse_config_toml(
            "relay_url = 'r'\nper_job_budget_sats = 1\n[sandbox]\nmode = \"docker\"\n",
        )
        .expect("a pre-mcp_tools sandbox must parse unchanged");
        assert!(config.sandbox.expect("[sandbox] present").mcp_tools.is_empty());
    }

    // ---- [[sandbox.held_tools]] — the Holder route's config surface -------------------------------

    #[test]
    fn held_tools_parse_as_a_list_and_default_their_optional_fields() {
        let config = parse_config_toml(
            r#"
            relay_url = "r"
            per_job_budget_sats = 1
            [sandbox]
            mode = "docker"
            [[sandbox.held_tools]]
            server_name = "figma"
            image = "my-figma-holder:latest"
            config = "/etc/maxplayer/figma-offering.json"
            credential_file = "/home/seller/.config/maxplayer/figma-cred.json"
            [[sandbox.held_tools]]
            server_name = "jira"
            image = "my-jira-holder:latest"
            config = "/etc/maxplayer/jira-offering.json"
            credential_file = "/home/seller/.config/maxplayer/jira-cred.json"
            required = true
            "#,
        )
        .expect("held tools must parse");
        let held = config.sandbox.expect("[sandbox]").held_tools;
        assert_eq!(held.len(), 2);
        assert_eq!(held[0].server_name, "figma");
        assert_eq!(held[0].image, "my-figma-holder:latest");
        assert_eq!(held[0].config, PathBuf::from("/etc/maxplayer/figma-offering.json"));
        assert_eq!(held[0].vendor_base_url, None);
        assert_eq!(held[0].vendor_cli, None);
        assert_eq!(held[0].network, None);
        assert!(!held[0].required, "a held tool is optional unless the seat says otherwise");
        assert_eq!(held[1].server_name, "jira");
        assert!(held[1].required);
    }

    #[test]
    fn a_held_tool_without_a_server_name_or_with_an_unknown_key_is_refused() {
        let error = toml::from_str::<HeldToolConfig>(
            r#"
            image = "my-holder:latest"
            config = "/abs/c.json"
            credential_file = "/abs/cred.json"
            "#,
        )
        .expect_err("the server name is required");
        assert!(error.to_string().contains("server_name"), "{error}");
        let error = toml::from_str::<HeldToolConfig>(
            r#"
            server_name = "figma"
            image = "my-holder:latest"
            config = "/abs/c.json"
            credential = "/abs/cred.json"
            "#,
        )
        .expect_err("a misspelled key must be refused, not ignored");
        assert!(error.to_string().contains("unknown field"), "{error}");
    }

    #[test]
    fn a_sandbox_without_held_tools_parses_to_an_empty_list() {
        let config = parse_config_toml(
            "relay_url = 'r'\nper_job_budget_sats = 1\n[sandbox]\nmode = \"docker\"\n",
        )
        .expect("a pre-held_tools sandbox must parse unchanged");
        assert!(config.sandbox.expect("[sandbox]").held_tools.is_empty());
    }

    #[test]
    fn a_list_of_endpoint_flags_parses_in_order() {
        let new = r#"
            path = "/home/seller/.config/cursor/auth.json"
            field = "accessToken"
            env = "CURSOR_AUTH_TOKEN"
            upstream = "https://api2.cursor.sh"
            endpoint_args = ["--endpoint", "--agent-endpoint"]
        "#;
        let cred: super::FileCredential = toml::from_str(new).expect("a list must parse");
        assert_eq!(
            cred.endpoint_args,
            vec!["--endpoint".to_owned(), "--agent-endpoint".to_owned()]
        );
    }

    // A string is taken as ONE flag, verbatim. Two flags crammed into one string is a shell line
    // wearing a flag's clothes, and splitting it would make this seam an argv parser — the thing
    // `deserialize_agent_command_argv` refuses outright. Refused, not split.
    #[test]
    fn an_endpoint_flag_containing_whitespace_is_refused_rather_than_split() {
        for spelling in [
            r#"endpoint_arg = "--endpoint --agent-endpoint""#,
            r#"endpoint_args = ["--endpoint --agent-endpoint"]"#,
        ] {
            let config = format!(
                r#"
                path = "/home/seller/.config/cursor/auth.json"
                field = "accessToken"
                env = "CURSOR_AUTH_TOKEN"
                upstream = "https://api2.cursor.sh"
                {spelling}
                "#
            );
            let error = toml::from_str::<super::FileCredential>(&config)
                .expect_err("a whitespace-bearing flag must be refused");
            assert!(
                error.to_string().contains("whitespace"),
                "the error must say why, got: {error}"
            );
        }
    }

    #[test]
    fn an_empty_endpoint_flag_list_is_refused() {
        let config = r#"
            path = "/home/seller/.config/cursor/auth.json"
            field = "accessToken"
            env = "CURSOR_AUTH_TOKEN"
            upstream = "https://api2.cursor.sh"
            endpoint_args = []
        "#;
        let error = toml::from_str::<super::FileCredential>(config)
            .expect_err("an empty list leaves the client talking to the vendor");
        assert!(
            error.to_string().contains("at least one"),
            "the error must name the requirement, got: {error}"
        );
    }

    // Leading/trailing whitespace is the case a `split_whitespace().count() > 1` guard misses: those
    // yield exactly ONE word and pass, then reach argv with the padding still attached — an element
    // the client reads as a different flag than the one written. The guard is on ANY whitespace, and
    // a padded flag is REFUSED rather than quietly trimmed, so a typo in config surfaces as a config
    // error instead of as a client that mysteriously ignores its redirect.
    #[test]
    fn a_padded_endpoint_flag_is_refused_not_trimmed() {
        for (label, spelling) in [
            ("leading space", r#"endpoint_arg = " --endpoint""#),
            ("trailing space", r#"endpoint_arg = "--endpoint ""#),
            ("both", r#"endpoint_arg = " --endpoint ""#),
            ("leading tab", r#"endpoint_arg = "\t--endpoint""#),
            ("trailing newline", r#"endpoint_arg = "--endpoint\n""#),
            ("padded list entry", r#"endpoint_args = ["--endpoint", " --agent-endpoint"]"#),
        ] {
            let config = format!(
                r#"
                path = "/home/seller/.config/cursor/auth.json"
                field = "accessToken"
                env = "CURSOR_AUTH_TOKEN"
                upstream = "https://api2.cursor.sh"
                {spelling}
                "#
            );
            match toml::from_str::<super::FileCredential>(&config) {
                Ok(parsed) => panic!(
                    "{label} parsed as {:?}; a padded flag must be refused, not trimmed",
                    parsed.endpoint_args
                ),
                Err(error) => assert!(
                    error.to_string().contains("whitespace"),
                    "{label}: the error must name whitespace as the cause, got: {error}"
                ),
            }
        }
    }
}
