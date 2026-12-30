//! `maxplayer wallet pending` and the `wallet_pending` MCP tool (#1486, spec item 1): a READ-ONLY
//! listing of the tokens this wallet sent whose proofs are still `PENDING_SPENT` locally, with each
//! token's state at its mint.
//!
//! A completed send leaves its token's proofs `PENDING_SPENT` until something finalises them, and
//! nothing does yet (#314). So the local state cannot tell a token the payee redeemed from one it
//! never collected. This listing asks the mint (NUT-07 `checkstate`) and reports per token.
//!
//! **Tokens.** cdk writes one `Outgoing` transaction per completed send, and its `ys` are
//! exactly the proofs put in that token (`send/saga/mod.rs`: `add_transaction` in `confirm`, for the
//! swapped and the exact-proof send alike). So a `PENDING_SPENT` proof is grouped with the other
//! proofs listed in the same outgoing transaction; that transaction gives the token's date, its send
//! operation (`saga_id`) and, for a job payment, the payment attempt (the `mobee_attempt_id`
//! metadata the pay path sets). A `PENDING_SPENT` proof no outgoing transaction lists cannot be
//! attributed to a token: those are grouped per mint and per creating operation, with no
//! transaction id.
//!
//! **Read-only.** The wallet database is opened with `SQLITE_OPEN_READ_ONLY` (never through cdk's
//! store, whose open runs migrations), two `SELECT`s read the `proof` and `transactions` rows, and
//! NUT-07 requests change nothing at the mint. No proof state is finalised (that is #314), no saga is
//! touched, and a missing database is an empty listing, never a new file. The column encodings
//! are cdk-sql-common 0.18.8's (`add_transaction`, `update_proofs`); the tests write rows through
//! cdk's own store and read them here, so a cdk bump that changes them fails the tests.
//!
//! **Never a guess.** A proof's state comes only from the mint's own answer for that proof's `Y`.
//! A proof the mint did not answer (unreachable, timed out, an error, a reply without that `Y`,
//! conflicting answers, or the time budget ran out) reads `unknown`, and the listing still
//! succeeds: a failure to read the mint is reported in the listing, never as an error.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cashu::{MintUrl, PublicKey, State};
use cdk::nuts::CheckStateRequest;
use cdk::wallet::types::TransactionDirection;
use cdk::wallet::MintConnector;
use serde::Serialize;
use serde_json::{Value, json};
use tokio::time::Instant;

use crate::mint_http::MintHttpClient;
use crate::wallet_ops::{WalletOpsError, normalize_mint_url};

/// Most `Y`s in one NUT-07 request. NUT-07 sets no limit and mints cap request sizes differently,
/// so this stays small: 1,000 pending proofs are ten requests.
pub const CHECKSTATE_CHUNK: usize = 100;

/// Bound on ONE `checkstate` request (the same bound as every other mint read on the pay path).
pub const CHECKSTATE_REQUEST_TIMEOUT: Duration = crate::payment_wallet::MINT_TOUCH_TIMEOUT;

/// Total time the CLI spends, from the start of the listing; proofs not asked by then read
/// `unknown`.
pub const CLI_CHECK_BUDGET: Duration = Duration::from_secs(60);

/// Total time the MCP tool spends, from the start of the listing (the local read included). Mints
/// are asked concurrently, so this stays under the 15 s MCP tool deadline.
pub const MCP_CHECK_BUDGET: Duration = Duration::from_secs(10);

/// How long the read-only database open waits on a writer's lock.
const READ_BUSY_TIMEOUT: Duration = Duration::from_secs(2);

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
/// [`CHECKSTATE_REQUEST_TIMEOUT`]. One HTTP client per mint, so the chunks of one mint reuse its
/// connection. A `nostr://` mint is not asked by this listing (#1486 leaves it out of scope): its
/// proofs read `unknown`.
#[derive(Default)]
pub struct MintCheckState {
    clients: Mutex<HashMap<String, Arc<MintHttpClient>>>,
}

impl MintCheckState {
    pub fn new() -> Self {
        Self::default()
    }

    fn client(&self, mint_url: &MintUrl) -> Result<Arc<MintHttpClient>, String> {
        let mut clients = self
            .clients
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(client) = clients.get(&mint_url.to_string()) {
            return Ok(client.clone());
        }
        let client = Arc::new(
            crate::mint_http::client(mint_url.clone()).map_err(|error| error.to_string())?,
        );
        clients.insert(mint_url.to_string(), client.clone());
        Ok(client)
    }
}

impl StateSource for MintCheckState {
    fn check_state<'a>(&'a self, mint_url: &'a MintUrl, ys: Vec<PublicKey>) -> StateCheck<'a> {
        Box::pin(async move {
            if crate::mint_wire::is_nostr_scheme(&mint_url.to_string()) {
                return Err("nostr:// mint: not checked by this listing".to_owned());
            }
            let client = self.client(mint_url)?;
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

/// The listing for the wallet in `wallet_dir` (a home's `wallet/`). `budget` runs from this call:
/// the local read and every mint request share it.
pub async fn pending_at(
    wallet_dir: &Path,
    mint_filter: Option<&str>,
    source: &dyn StateSource,
    budget: Duration,
) -> Result<PendingReport, WalletOpsError> {
    let deadline = Instant::now() + budget;
    let filter = mint_filter.map(normalize_mint_url).transpose()?;
    let path = crate::shared_wallet::wallet_db_path(wallet_dir);
    let busy = READ_BUSY_TIMEOUT.min(budget);
    let rows = tokio::task::spawn_blocking(move || read_wallet(&path, filter.as_deref(), busy))
        .await
        .map_err(|error| WalletOpsError::Wallet(format!("reading the wallet: {error}")))?
        .map_err(WalletOpsError::Wallet)?;
    Ok(pending_report(rows, source, deadline).await)
}

/// [`pending_at`] against the mints, from a synchronous caller (the CLI).
pub fn pending_blocking(
    wallet_dir: &Path,
    mint_filter: Option<&str>,
) -> Result<PendingReport, WalletOpsError> {
    crate::runtime_guard::refuse_nested_block_on("pending_blocking")
        .map_err(WalletOpsError::Wallet)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| WalletOpsError::Wallet(error.to_string()))?;
    runtime.block_on(pending_at(
        wallet_dir,
        mint_filter,
        &MintCheckState::new(),
        CLI_CHECK_BUDGET,
    ))
}

/// A `PENDING_SPENT` proof row.
#[derive(Debug, Clone)]
struct PendingRow {
    y: PublicKey,
    /// Normalized.
    mint_url: String,
    amount: u64,
    created_by: Option<String>,
}

/// An `Outgoing` transaction row: one completed send.
#[derive(Debug, Clone)]
struct SentRow {
    id: String,
    ys: Vec<PublicKey>,
    timestamp: u64,
    attempt_id: Option<String>,
    saga_id: Option<String>,
}

/// What the listing reads from the wallet database.
#[derive(Debug, Default)]
struct WalletRows {
    pending: Vec<PendingRow>,
    sent: Vec<SentRow>,
}

/// Read the `PENDING_SPENT` sat proofs (at `mint_filter`, a normalized URL, if given) and, when there
/// are any, the outgoing transactions. Opens the file read-only; a missing file reads empty, any
/// other failure to reach it is an error. SQLite still needs the `-shm` file of a WAL database, so
/// the directory must be writable unless the wallet's own `-wal`/`-shm` already exist (a live home
/// always has them).
fn read_wallet(
    path: &PathBuf,
    mint_filter: Option<&str>,
    busy: Duration,
) -> Result<WalletRows, String> {
    use rusqlite::OpenFlags;
    match std::fs::metadata(path) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(WalletRows::default());
        }
        Err(error) => return Err(format!("checking the wallet database: {error}")),
    }
    let conn = rusqlite::Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|error| format!("opening the wallet database read-only: {error}"))?;
    conn.busy_timeout(busy).map_err(|error| error.to_string())?;
    let read = |error: rusqlite::Error| format!("reading the wallet database: {error}");

    let mut pending = Vec::new();
    let mut statement = conn
        .prepare(
            "SELECT y, mint_url, amount, created_by_operation FROM proof \
             WHERE state = ?1 AND lower(unit) = 'sat'",
        )
        .map_err(read)?;
    let mut rows = statement
        .query([State::PendingSpent.to_string()])
        .map_err(read)?;
    while let Some(row) = rows.next().map_err(read)? {
        let y: Vec<u8> = row.get(0).map_err(read)?;
        let mint_url: String = row.get(1).map_err(read)?;
        let amount: i64 = row.get(2).map_err(read)?;
        let created_by: Option<String> = row.get(3).map_err(read)?;
        let y = PublicKey::from_slice(&y).map_err(|error| format!("stored proof y: {error}"))?;
        let mint_url = normalize_mint_url(&mint_url)
            .map_err(|error| format!("stored proof mint URL: {error}"))?;
        if mint_filter.is_some_and(|filter| filter != mint_url) {
            continue;
        }
        pending.push(PendingRow {
            y,
            mint_url,
            amount: u64::try_from(amount).unwrap_or(0),
            created_by,
        });
    }
    if pending.is_empty() {
        return Ok(WalletRows::default());
    }

    // The `status` column came with cdk 0.18. This read never migrates, so a wallet no 0.18 build has
    // opened yet lacks it; every row there is a completed send. `Failed` rows go last: a send that
    // failed after its row was written can share a proof with the send that then used it, and the
    // first row listing a proof wins.
    let has_status: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('transactions') WHERE name = 'status')",
            [],
            |row| row.get(0),
        )
        .map_err(read)?;
    let order = if has_status {
        " ORDER BY status = 'failed'"
    } else {
        ""
    };
    let mut sent = Vec::new();
    let mut statement = conn
        .prepare(&format!(
            "SELECT id, ys, timestamp, metadata, saga_id FROM transactions \
             WHERE direction = ?1{order}"
        ))
        .map_err(read)?;
    let mut rows = statement
        .query([TransactionDirection::Outgoing.to_string()])
        .map_err(read)?;
    while let Some(row) = rows.next().map_err(read)? {
        let id: Vec<u8> = row.get(0).map_err(read)?;
        let ys: Vec<u8> = row.get(1).map_err(read)?;
        let timestamp: i64 = row.get(2).map_err(read)?;
        let metadata: Option<String> = row.get(3).map_err(read)?;
        let saga_id: Option<String> = row.get(4).map_err(read)?;
        // cdk stores the ys as concatenated 33-byte keys; a row it could not read is skipped, its
        // proofs then list as unattributed.
        let Ok(ys) = ys
            .chunks(33)
            .map(PublicKey::from_slice)
            .collect::<Result<Vec<_>, _>>()
        else {
            continue;
        };
        let attempt_id = metadata
            .and_then(|text| serde_json::from_str::<HashMap<String, String>>(&text).ok())
            .and_then(|mut map| map.remove(crate::payment_wallet::ATTEMPT_METADATA));
        sent.push(SentRow {
            id: hex::encode(id),
            ys,
            timestamp: u64::try_from(timestamp).unwrap_or(0),
            attempt_id,
            saga_id,
        });
    }
    Ok(WalletRows { pending, sent })
}

/// Which token a `PENDING_SPENT` proof belongs to.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum TokenKey {
    /// Listed by this outgoing transaction (an index into the transaction list).
    Transaction(usize),
    /// Listed by no outgoing transaction: grouped by its creating operation, if any.
    Unattributed(Option<String>),
}

/// Group the rows into tokens, ask the mints until `deadline`, and total per mint.
async fn pending_report(
    rows: WalletRows,
    source: &dyn StateSource,
    deadline: Instant,
) -> PendingReport {
    let WalletRows { pending, sent } = rows;
    if pending.is_empty() {
        return PendingReport::default();
    }
    let mut token_of_y: HashMap<PublicKey, usize> = HashMap::new();
    for (index, transaction) in sent.iter().enumerate() {
        for y in &transaction.ys {
            // cdk lists each sent proof in one live transaction; should two list it, the first wins
            // (failed sends are read last).
            token_of_y.entry(*y).or_insert(index);
        }
    }

    let mut groups: BTreeMap<(String, TokenKey), Vec<PendingRow>> = BTreeMap::new();
    for row in pending {
        let key = match token_of_y.get(&row.y) {
            Some(index) => TokenKey::Transaction(*index),
            None => TokenKey::Unattributed(row.created_by.clone()),
        };
        groups
            .entry((row.mint_url.clone(), key))
            .or_default()
            .push(row);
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
            .map(|(mint_url, ys)| check_mint(source, mint_url, ys, deadline)),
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
        let transaction: Option<&SentRow> = match key {
            TokenKey::Transaction(index) => sent.get(index),
            TokenKey::Unattributed(_) => None,
        };
        let mut proof_states = StateTotals::default();
        let mut seen = HashSet::new();
        let mut amount_sats = 0u64;
        let mut sats = StateTotals::default();
        for row in &rows {
            let state = states.get(&row.y).copied().unwrap_or(MintState::Unknown);
            proof_states.add(state, 1);
            sats.add(state, row.amount);
            seen.insert(state);
            amount_sats = amount_sats.saturating_add(row.amount);
        }
        let mint_state = if seen.contains(&MintState::Unknown) {
            MintState::Unknown
        } else if seen.len() == 1 {
            seen.into_iter().next().unwrap_or(MintState::Unknown)
        } else {
            MintState::Mixed
        };
        if let Some(totals) = mints.get_mut(&mint_url) {
            totals.tokens += 1;
            totals.proofs += rows.len() as u64;
            totals.amount_sats = totals.amount_sats.saturating_add(amount_sats);
            for (state, value) in [
                (MintState::Spent, sats.spent),
                (MintState::Unspent, sats.unspent),
                (MintState::Pending, sats.pending),
                (MintState::Unknown, sats.unknown),
            ] {
                totals.sats.add(state, value);
            }
            totals.checked &= proof_states.unknown == 0;
        }
        tokens.push(PendingToken {
            transaction_id: transaction.map(|transaction| transaction.id.clone()),
            sent_at_unix: transaction.map(|transaction| transaction.timestamp),
            sent_at: transaction.map(|transaction| utc_timestamp(transaction.timestamp)),
            amount_sats,
            proofs: rows.len() as u64,
            mint_state,
            proof_states,
            attempt_id: transaction.and_then(|transaction| transaction.attempt_id.clone()),
            operation_id: transaction
                .and_then(|transaction| transaction.saga_id.clone())
                .or_else(|| common_creator(&rows)),
            mint_url,
        });
    }
    tokens.sort_by(|a, b| {
        (
            &a.mint_url,
            a.sent_at_unix,
            &a.transaction_id,
            &a.operation_id,
        )
            .cmp(&(
                &b.mint_url,
                b.sent_at_unix,
                &b.transaction_id,
                &b.operation_id,
            ))
    });
    PendingReport {
        mints: mints.into_values().collect(),
        tokens,
    }
}

/// The operation every row names as its creator, when they all name the same one.
fn common_creator(rows: &[PendingRow]) -> Option<String> {
    let first = rows.first()?.created_by.clone()?;
    rows.iter()
        .all(|row| row.created_by.as_deref() == Some(first.as_str()))
        .then_some(first)
}

/// Ask one mint for the states of `ys`, [`CHECKSTATE_CHUNK`] at a time, until `deadline`. Returns
/// the answered states and, when any proof is left unanswered, why (the first reason). Stops
/// asking a mint after a failed request or a reply with no usable state, so a dead or broken mint
/// costs one request, not one per chunk.
async fn check_mint(
    source: &dyn StateSource,
    mint_url: &str,
    ys: &[PublicKey],
    deadline: Instant,
) -> (HashMap<PublicKey, MintState>, Option<String>) {
    let mut answered = HashMap::new();
    let mint = match MintUrl::from_str(mint_url) {
        Ok(mint) => mint,
        Err(error) => return (answered, Some(format!("invalid mint URL: {error}"))),
    };
    let out_of_time = || "time budget used up before every proof was asked".to_owned();
    let mut error: Option<String> = None;
    for chunk in ys.chunks(CHECKSTATE_CHUNK) {
        let now = Instant::now();
        if now >= deadline {
            error.get_or_insert_with(out_of_time);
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
                error.get_or_insert(why);
                break;
            }
        };
        let (chunk_answers, unanswered) = answers_for(chunk, states);
        let usable = chunk_answers.len();
        answered.extend(chunk_answers);
        if unanswered > 0 {
            error.get_or_insert_with(|| {
                format!(
                    "partial answer: the mint gave a usable state for {usable} of {} proofs in one request",
                    usable + unanswered
                )
            });
        }
        if usable == 0 {
            break;
        }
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
        if let Some(previous) = answers.insert(state.y, read)
            && previous != read
        {
            conflicting.insert(state.y);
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
