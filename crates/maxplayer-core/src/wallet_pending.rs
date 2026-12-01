//! `maxplayer wallet pending` and the `wallet_pending` MCP tool (#1486, spec item 1): a READ-ONLY
//! listing of the tokens this wallet sent whose proofs are still `PENDING_SPENT` locally, with each
//! token's state at its mint.
//!
//! A completed send leaves its token's proofs `PENDING_SPENT` until something finalises them, and
//! nothing does yet (#314). So the local state cannot tell a token the payee redeemed from one it
//! never collected. This listing asks the mint (NUT-07 `checkstate`) and reports per token.
//!
//! **Tokens.** cdk 0.17.2 writes one `Outgoing` transaction per completed send, and its `ys` are
//! exactly the proofs put in that token (`send/saga/mod.rs`: `add_transaction` in `confirm`). So a
//! `PENDING_SPENT` proof is grouped with the other proofs listed in the same outgoing transaction;
//! that transaction gives the token's date, its send operation (`saga_id`) and, for a job payment,
//! the payment attempt (the `mobee_attempt_id` metadata the pay path sets). A `PENDING_SPENT` proof
//! no outgoing transaction lists cannot be attributed to a token: those are grouped per mint and per
//! creating operation, with no transaction id.
//!
//! **Read-only.** One store open (as `wallet balance` does), two reads (`get_proofs`,
//! `list_transactions`), then NUT-07 requests, which change nothing at the mint. Nothing is
//! written: no proof state is finalised (that is #314), no saga is touched, and a home without a
//! wallet database gets an empty listing rather than a new database.
//!
//! **Never a guess.** A proof's state comes only from the mint's own answer for that proof's `Y`.
//! A proof the mint did not answer (unreachable, timed out, an error, a reply without that `Y`,
//! conflicting answers, or the time budget ran out) reads `unknown`, and the listing still
//! succeeds: a failure to read the mint is reported in the listing, never as an error.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::str::FromStr;
use std::time::Duration;

use cashu::{MintUrl, PublicKey, State};
use cdk::cdk_database::{self, WalletDatabase};
use cdk::nuts::{CheckStateRequest, CurrencyUnit};
use cdk::wallet::types::{ProofInfo, Transaction, TransactionDirection};
use cdk::wallet::{HttpClient, MintConnector};
use serde::Serialize;
use serde_json::{Value, json};

use crate::home::MaxplayerHome;
use crate::wallet_ops::{WalletOpsError, normalize_mint_url};

/// Most `Y`s in one NUT-07 request. NUT-07 sets no limit and mints cap request sizes differently,
/// so this stays small: 1,000 pending proofs are ten requests.
pub const CHECKSTATE_CHUNK: usize = 100;

/// Bound on ONE `checkstate` request (the same bound as every other mint read on the pay path).
pub const CHECKSTATE_REQUEST_TIMEOUT: Duration = crate::payment_wallet::MINT_TOUCH_TIMEOUT;

/// Total time the CLI spends asking one mint; proofs not asked by then read `unknown`.
pub const CLI_CHECK_BUDGET: Duration = Duration::from_secs(60);

/// Total time the MCP tool spends asking one mint. Mints are asked concurrently, so this stays
/// under the MCP tool deadline with room for the local reads.
pub const MCP_CHECK_BUDGET: Duration = Duration::from_secs(10);

/// One proof's (or, aggregated, one token's) state at its mint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MintState {
    /// The mint reports the proof spent: the payee (or whoever held the token) redeemed it.
    Spent,
    /// The mint reports the proof unspent: the token was never redeemed and is still valid.
    Unspent,
    /// The mint reports the proof pending (a melt or swap in flight at the mint).
    Pending,
    /// No mint answer for this proof. Never a guess.
    Unknown,
    /// A token only: its proofs have different known states.
    Mixed,
}

impl MintState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Spent => "spent",
            Self::Unspent => "unspent",
            Self::Pending => "pending",
            Self::Unknown => "unknown",
            Self::Mixed => "mixed",
        }
    }

    /// The state a mint answered. `Reserved`/`PendingSpent` are wallet-local states no mint sends,
    /// so such an answer is not trusted.
    fn from_answer(state: State) -> Self {
        match state {
            State::Spent => Self::Spent,
            State::Unspent => Self::Unspent,
            State::Pending => Self::Pending,
            State::Reserved | State::PendingSpent => Self::Unknown,
        }
    }
}

/// How many proofs (or sats) of a token or mint are in each state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct StateTotals {
    pub spent: u64,
    pub unspent: u64,
    pub pending: u64,
    pub unknown: u64,
}

impl StateTotals {
    fn add(&mut self, state: MintState, value: u64) {
        let slot = match state {
            MintState::Spent => &mut self.spent,
            MintState::Unspent => &mut self.unspent,
            MintState::Pending => &mut self.pending,
            MintState::Unknown | MintState::Mixed => &mut self.unknown,
        };
        *slot = slot.saturating_add(value);
    }
}

/// One sent token whose proofs are still `PENDING_SPENT` in this wallet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PendingToken {
    /// Normalized mint URL.
    pub mint_url: String,
    /// The cdk transaction id of the send (hex), or `None` for proofs no outgoing transaction lists.
    pub transaction_id: Option<String>,
    /// When the token was created (the transaction's timestamp), unix seconds.
    pub sent_at_unix: Option<u64>,
    /// The same instant as `YYYY-MM-DDTHH:MM:SSZ`.
    pub sent_at: Option<String>,
    /// Sats in this token's `PENDING_SPENT` proofs.
    pub amount_sats: u64,
    /// Number of this token's `PENDING_SPENT` proofs.
    pub proofs: u64,
    /// The token's state at the mint: the proofs' common state, `unknown` when any proof has no
    /// answer, `mixed` when known states differ.
    pub mint_state: MintState,
    /// Proof count per state.
    pub proof_states: StateTotals,
    /// The buyer payment attempt that sent the token (job payments only).
    pub attempt_id: Option<String>,
    /// The cdk send operation (saga) that created the token.
    pub operation_id: Option<String>,
}

/// Per-mint totals of the listing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MintPending {
    pub mint_url: String,
    pub tokens: u64,
    pub proofs: u64,
    pub amount_sats: u64,
    /// Sats per proof state at the mint.
    pub sats: StateTotals,
    /// Whether every proof at this mint got a mint answer.
    pub checked: bool,
    /// Why some proofs read `unknown` (the first failure), when any did.
    pub error: Option<String>,
}

/// The whole listing: per-mint totals and every token, ordered by mint, then send time.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PendingReport {
    pub mints: Vec<MintPending>,
    pub tokens: Vec<PendingToken>,
}

impl PendingReport {
    /// The `--json` / MCP shape. Spent tokens (redeemed by the payee: the common case) are listed
    /// only with `include_spent`; the per-mint totals always count them, and `spent_tokens_hidden`
    /// says how many were left out.
    pub fn to_json(&self, include_spent: bool) -> Value {
        let (listed, hidden): (Vec<&PendingToken>, Vec<&PendingToken>) = self
            .tokens
            .iter()
            .partition(|token| include_spent || token.mint_state != MintState::Spent);
        json!({
            "mints": self.mints,
            "tokens": listed,
            "spent_tokens_hidden": hidden.len(),
        })
    }
}

/// A boxed NUT-07 answer: the mint's states for the requested `Y`s, or why there is none.
pub type StateCheck<'a> =
    Pin<Box<dyn Future<Output = Result<Vec<cashu::ProofState>, String>> + Send + 'a>>;

/// Where proof states come from: the mint over NUT-07 in production, a script in tests.
pub trait StateSource: Send + Sync {
    fn check_state<'a>(&'a self, mint_url: &'a MintUrl, ys: Vec<PublicKey>) -> StateCheck<'a>;
}

/// NUT-07 `checkstate` over HTTPS, one request per call, bounded by
/// [`CHECKSTATE_REQUEST_TIMEOUT`]. A `nostr://` mint is not asked by this listing (#1486 leaves
/// it out of scope): its proofs read `unknown`.
pub struct MintCheckState;

impl StateSource for MintCheckState {
    fn check_state<'a>(&'a self, mint_url: &'a MintUrl, ys: Vec<PublicKey>) -> StateCheck<'a> {
        Box::pin(async move {
            if crate::mint_wire::is_nostr_scheme(&mint_url.to_string()) {
                return Err("nostr:// mint: not checked by this listing".to_owned());
            }
            let client = HttpClient::new(mint_url.clone(), None);
            match tokio::time::timeout(
                CHECKSTATE_REQUEST_TIMEOUT,
                client.post_check_state(CheckStateRequest { ys }),
            )
            .await
            {
                Ok(Ok(response)) => Ok(response.states),
                Ok(Err(error)) => Err(format!("checkstate failed: {error}")),
                Err(_elapsed) => Err(format!(
                    "checkstate: no answer within {CHECKSTATE_REQUEST_TIMEOUT:?}"
                )),
            }
        })
    }
}

/// The listing for a home. A home without a wallet database lists nothing and creates none.
pub async fn pending_async(
    home: &MaxplayerHome,
    mint_filter: Option<&str>,
    source: &dyn StateSource,
    budget: Duration,
) -> Result<PendingReport, WalletOpsError> {
    let filter = mint_filter.map(normalize_mint_url).transpose()?;
    let path = crate::wallet_ops::sqlite_path(&home.wallet_dir);
    if !path.exists() {
        return Ok(PendingReport::default());
    }
    let store = cdk_sqlite::wallet::WalletSqliteDatabase::new(path)
        .await
        .map_err(|error| WalletOpsError::Wallet(error.to_string()))?;
    pending_report(&store, filter.as_deref(), source, budget)
        .await
        .map_err(WalletOpsError::Wallet)
}

/// [`pending_async`] against the mints, from a synchronous caller (the CLI).
pub fn pending_blocking(
    home: &MaxplayerHome,
    mint_filter: Option<&str>,
) -> Result<PendingReport, WalletOpsError> {
    crate::runtime_guard::refuse_nested_block_on("pending_blocking")
        .map_err(WalletOpsError::Wallet)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| WalletOpsError::Wallet(error.to_string()))?;
    runtime.block_on(pending_async(
        home,
        mint_filter,
        &MintCheckState,
        CLI_CHECK_BUDGET,
    ))
}

/// Which token a `PENDING_SPENT` proof belongs to.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum TokenKey {
    /// Listed by this outgoing transaction (an index into the transaction list).
    Transaction(usize),
    /// Listed by no outgoing transaction: grouped by its creating operation, if any.
    Unattributed(Option<String>),
}

/// The listing over an open wallet store. `mint_filter` is a normalized mint URL. Reads only.
pub async fn pending_report<D>(
    store: &D,
    mint_filter: Option<&str>,
    source: &dyn StateSource,
    budget: Duration,
) -> Result<PendingReport, String>
where
    D: WalletDatabase<cdk_database::Error> + ?Sized,
{
    let mut proofs: Vec<(String, ProofInfo)> = Vec::new();
    for proof in store
        .get_proofs(
            None,
            Some(CurrencyUnit::Sat),
            Some(vec![State::PendingSpent]),
            None,
        )
        .await
        .map_err(|error| format!("reading pending proofs: {error}"))?
    {
        let mint_url = normalize_mint_url(&proof.mint_url.to_string())
            .map_err(|error| format!("stored proof mint URL: {error}"))?;
        if mint_filter.is_none_or(|filter| filter == mint_url) {
            proofs.push((mint_url, proof));
        }
    }
    if proofs.is_empty() {
        return Ok(PendingReport::default());
    }

    let transactions = store
        .list_transactions(None, Some(TransactionDirection::Outgoing), None)
        .await
        .map_err(|error| format!("reading outgoing transactions: {error}"))?;
    let mut token_of_y: HashMap<PublicKey, usize> = HashMap::new();
    for (index, transaction) in transactions.iter().enumerate() {
        for y in &transaction.ys {
            // cdk lists each sent proof in one transaction; should two list it, the first wins.
            token_of_y.entry(*y).or_insert(index);
        }
    }

    let mut groups: BTreeMap<(String, TokenKey), Vec<ProofInfo>> = BTreeMap::new();
    for (mint_url, proof) in proofs {
        let key = match token_of_y.get(&proof.y) {
            Some(index) => TokenKey::Transaction(*index),
            None => TokenKey::Unattributed(proof.created_by_operation.map(|id| id.to_string())),
        };
        groups.entry((mint_url, key)).or_default().push(proof);
    }

    // Ask each mint for the states of its proofs, all mints at once.
    let mut ys_by_mint: BTreeMap<String, Vec<PublicKey>> = BTreeMap::new();
    for ((mint_url, _), rows) in &groups {
        ys_by_mint
            .entry(mint_url.clone())
            .or_default()
            .extend(rows.iter().map(|row| row.y));
    }
    let answers = futures_util::future::join_all(
        ys_by_mint
            .iter()
            .map(|(mint_url, ys)| check_mint(source, mint_url, ys, budget)),
    )
    .await;
    let mut states: HashMap<PublicKey, MintState> = HashMap::new();
    let mut mints: BTreeMap<String, MintPending> = BTreeMap::new();
    for (mint_url, (answered, error)) in ys_by_mint.keys().zip(answers) {
        states.extend(answered);
        mints.insert(
            mint_url.clone(),
            MintPending {
                mint_url: mint_url.clone(),
                tokens: 0,
                proofs: 0,
                amount_sats: 0,
                sats: StateTotals::default(),
                checked: true,
                error,
            },
        );
    }

    let mut tokens = Vec::with_capacity(groups.len());
    for ((mint_url, key), rows) in groups {
        let transaction: Option<&Transaction> = match key {
            TokenKey::Transaction(index) => transactions.get(index),
            TokenKey::Unattributed(_) => None,
        };
        let totals = mints
            .get_mut(&mint_url)
            .ok_or_else(|| format!("internal: no totals for {mint_url}"))?;
        let mut proof_states = StateTotals::default();
        let mut seen = HashSet::new();
        let mut amount_sats = 0u64;
        for row in &rows {
            let state = states.get(&row.y).copied().unwrap_or(MintState::Unknown);
            let amount = u64::from(row.proof.amount);
            proof_states.add(state, 1);
            totals.sats.add(state, amount);
            seen.insert(state);
            amount_sats = amount_sats.saturating_add(amount);
        }
        let mint_state = if seen.contains(&MintState::Unknown) {
            MintState::Unknown
        } else if seen.len() == 1 {
            seen.into_iter().next().unwrap_or(MintState::Unknown)
        } else {
            MintState::Mixed
        };
        totals.tokens += 1;
        totals.proofs += rows.len() as u64;
        totals.amount_sats = totals.amount_sats.saturating_add(amount_sats);
        totals.checked &= proof_states.unknown == 0;
        tokens.push(PendingToken {
            transaction_id: transaction.map(|transaction| transaction.id().to_string()),
            sent_at_unix: transaction.map(|transaction| transaction.timestamp),
            sent_at: transaction.map(|transaction| utc_timestamp(transaction.timestamp)),
            amount_sats,
            proofs: rows.len() as u64,
            mint_state,
            proof_states,
            attempt_id: transaction.and_then(|transaction| {
                transaction
                    .metadata
                    .get(crate::payment_wallet::ATTEMPT_METADATA)
                    .cloned()
            }),
            operation_id: transaction
                .and_then(|transaction| transaction.saga_id.map(|id| id.to_string()))
                .or_else(|| common_creator(&rows)),
            mint_url,
        });
    }
    tokens.sort_by(|a, b| {
        (&a.mint_url, a.sent_at_unix, &a.transaction_id).cmp(&(
            &b.mint_url,
            b.sent_at_unix,
            &b.transaction_id,
        ))
    });
    Ok(PendingReport {
        mints: mints.into_values().collect(),
        tokens,
    })
}

/// The operation every row names as its creator, when they all name the same one.
fn common_creator(rows: &[ProofInfo]) -> Option<String> {
    let first = rows.first()?.created_by_operation?;
    rows.iter()
        .all(|row| row.created_by_operation == Some(first))
        .then(|| first.to_string())
}

/// Ask one mint for the states of `ys`, [`CHECKSTATE_CHUNK`] at a time, within `budget`. Returns
/// the answered states and, when any proof is left unanswered, why. Stops asking a mint after its
/// first failed request, so a dead mint costs one request timeout, not one per chunk.
async fn check_mint(
    source: &dyn StateSource,
    mint_url: &str,
    ys: &[PublicKey],
    budget: Duration,
) -> (HashMap<PublicKey, MintState>, Option<String>) {
    let mut answered = HashMap::new();
    let mint = match MintUrl::from_str(mint_url) {
        Ok(mint) => mint,
        Err(error) => return (answered, Some(format!("invalid mint URL: {error}"))),
    };
    let deadline = tokio::time::Instant::now() + budget;
    let out_of_time = || format!("time budget of {budget:?} used up before every proof was asked");
    let mut error = None;
    for chunk in ys.chunks(CHECKSTATE_CHUNK) {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            error = Some(out_of_time());
            break;
        }
        let reply =
            match tokio::time::timeout(deadline - now, source.check_state(&mint, chunk.to_vec()))
                .await
            {
                Ok(reply) => reply,
                Err(_elapsed) => Err(out_of_time()),
            };
        let states = match reply {
            Ok(states) => states,
            Err(why) => {
                error = Some(why);
                break;
            }
        };
        let (chunk_answers, unanswered) = answers_for(chunk, states);
        if unanswered > 0 && error.is_none() {
            error = Some(format!(
                "partial answer: the mint gave a usable state for {} of {} proofs in one request",
                chunk.len() - unanswered,
                chunk.len()
            ));
        }
        answered.extend(chunk_answers);
    }
    (answered, error)
}

/// The usable states in one mint reply for the `requested` `Y`s, and how many requested `Y`s got
/// none. A `Y` the request did not name is ignored; a `Y` answered twice with different states, or
/// with a state no mint sends, gets none.
fn answers_for(
    requested: &[PublicKey],
    states: Vec<cashu::ProofState>,
) -> (HashMap<PublicKey, MintState>, usize) {
    let wanted: HashSet<PublicKey> = requested.iter().copied().collect();
    let mut answers: HashMap<PublicKey, MintState> = HashMap::new();
    let mut conflicting = HashSet::new();
    for state in states {
        if !wanted.contains(&state.y) {
            continue;
        }
        let read = MintState::from_answer(state.state);
        if let Some(previous) = answers.insert(state.y, read) {
            if previous != read {
                conflicting.insert(state.y);
            }
        }
    }
    answers.retain(|y, state| !conflicting.contains(y) && *state != MintState::Unknown);
    let unanswered = wanted.len() - answers.len();
    (answers, unanswered)
}

/// `YYYY-MM-DDTHH:MM:SSZ` for a unix second (UTC).
pub fn utc_timestamp(unix: u64) -> String {
    let days = (unix / 86_400) as i64;
    let secs = unix % 86_400;
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        secs / 3_600,
        (secs / 60) % 60,
        secs % 60
    )
}

#[cfg(test)]
#[path = "wallet_pending/tests.rs"]
mod tests;
