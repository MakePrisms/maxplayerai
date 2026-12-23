//! Unit tests for [`super`]: token grouping, NUT-07 chunking, `unknown` on any missing answer, the
//! time budget, the JSON shape, and that the listing reads the database read-only and writes
//! nothing. Rows are written through cdk's own store, so the raw reads are checked against cdk's
//! encodings.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use cashu::secret::Secret;
use cashu::{Amount, CurrencyUnit, Id, Proof, ProofState, SecretKey};
use cdk::cdk_database::WalletDatabase;
use cdk::wallet::types::{
    ProofInfo, Transaction, TransactionDirection, TransactionStatus,
};
use cdk_sqlite::wallet::WalletSqliteDatabase;

use super::*;

static NEXT: AtomicU64 = AtomicU64::new(0);

const MINT: &str = "https://mint.pending.example";
const OTHER_MINT: &str = "https://other.pending.example";
const KEYSET: &str = "009a1f293253e41e";
const BUDGET: Duration = Duration::from_secs(30);

/// A fresh, empty wallet directory (removed on drop).
struct WalletDir(PathBuf);

impl WalletDir {
    fn new(label: &str) -> Self {
        let id = NEXT.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "maxplayer-wallet-pending-{label}-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn db(&self) -> PathBuf {
        crate::shared_wallet::wallet_db_path(&self.0)
    }

    /// cdk's own store on this directory's wallet file (created on first open).
    async fn store(&self) -> WalletSqliteDatabase {
        WalletSqliteDatabase::new(self.db()).await.unwrap()
    }
}

impl Drop for WalletDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn proof(mint: &str, amount: u64, secret: &str, state: State) -> ProofInfo {
    let proof = Proof::new(
        Amount::from(amount),
        Id::from_str(KEYSET).expect("keyset id"),
        Secret::new(secret),
        SecretKey::generate().public_key(),
    );
    ProofInfo::new(
        proof,
        MintUrl::from_str(mint).unwrap(),
        state,
        CurrencyUnit::Sat,
    )
    .expect("proof info")
}

fn pending_proofs(mint: &str, label: &str, amounts: &[u64]) -> Vec<ProofInfo> {
    amounts
        .iter()
        .enumerate()
        .map(|(i, amount)| proof(mint, *amount, &format!("{label}-{i}"), State::PendingSpent))
        .collect()
}

fn outgoing(mint: &str, rows: &[ProofInfo], timestamp: u64, attempt: Option<&str>) -> Transaction {
    let mut metadata = HashMap::new();
    if let Some(attempt) = attempt {
        metadata.insert(
            crate::payment_wallet::ATTEMPT_METADATA.to_owned(),
            attempt.to_owned(),
        );
    }
    Transaction {
        mint_url: MintUrl::from_str(mint).unwrap(),
        direction: TransactionDirection::Outgoing,
        amount: Amount::from(
            rows.iter()
                .map(|row| u64::from(row.proof.amount))
                .sum::<u64>(),
        ),
        fee: Amount::ZERO,
        unit: CurrencyUnit::Sat,
        ys: rows.iter().map(|row| row.y).collect(),
        timestamp,
        memo: None,
        metadata,
        quote_id: None,
        payment_request: None,
        payment_proof: None,
        payment_method: None,
        saga_id: Some(uuid::Uuid::new_v4()),
        status: TransactionStatus::Pending,
    }
}

/// Write proofs and their outgoing transactions through cdk's store.
async fn seed(dir: &WalletDir, proofs: Vec<ProofInfo>, transactions: Vec<Transaction>) {
    let store = dir.store().await;
    store.update_proofs(proofs, vec![]).await.unwrap();
    for transaction in transactions {
        store.add_transaction(transaction).await.unwrap();
    }
}

type Answer = Box<dyn Fn(&str, &[PublicKey]) -> Result<Vec<ProofState>, String> + Send + Sync>;

/// A scripted mint: answers each request with `answer` and records every request; a mint in
/// `hang` never answers.
struct Script {
    calls: Mutex<Vec<(String, usize)>>,
    answer: Answer,
    hang: Vec<String>,
}

impl Script {
    fn new(
        answer: impl Fn(&str, &[PublicKey]) -> Result<Vec<ProofState>, String> + Send + Sync + 'static,
    ) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            answer: Box::new(answer),
            hang: Vec::new(),
        }
    }

    /// Every requested proof reads `state`.
    fn all(state: State) -> Self {
        Self::new(move |_, ys| Ok(ys.iter().map(|y| answer(*y, state)).collect()))
    }

    fn hanging(mut self, mint: &str) -> Self {
        self.hang.push(mint.to_owned());
        self
    }

    fn sizes(&self) -> Vec<usize> {
        self.calls.lock().unwrap().iter().map(|(_, n)| *n).collect()
    }

    fn calls_to(&self, mint: &str) -> usize {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(url, _)| url.trim_end_matches('/') == mint)
            .count()
    }
}

fn answer(y: PublicKey, state: State) -> ProofState {
    ProofState {
        y,
        state,
        witness: None,
    }
}

impl StateSource for Script {
    fn check_state<'a>(&'a self, mint_url: &'a MintUrl, ys: Vec<PublicKey>) -> StateCheck<'a> {
        let mint = mint_url.to_string();
        self.calls.lock().unwrap().push((mint.clone(), ys.len()));
        if self
            .hang
            .iter()
            .any(|hang| hang == mint.trim_end_matches('/'))
        {
            return Box::pin(std::future::pending());
        }
        let reply = (self.answer)(mint.trim_end_matches('/'), &ys);
        Box::pin(async move { reply })
    }
}

#[tokio::test(flavor = "current_thread")]
async fn proofs_group_into_tokens_by_their_outgoing_transaction() {
    let dir = WalletDir::new("group");
    // Two 100-sat tokens (4 + 32 + 64), as #1486 measured, plus one proof no transaction lists.
    let a = pending_proofs(MINT, "a", &[4, 32, 64]);
    let b = pending_proofs(MINT, "b", &[4, 32, 64]);
    let orphan = proof(MINT, 8, "orphan", State::PendingSpent);
    // Rows in other states are not this listing's business.
    let spendable = proof(MINT, 16, "spendable", State::Unspent);
    let tx_a = outgoing(MINT, &a, 1_786_462_802, Some("attempt-a"));
    let tx_b = outgoing(MINT, &b, 1_786_466_402, None);
    let mut rows = a.clone();
    rows.extend(b.clone());
    rows.extend([orphan, spendable]);
    seed(&dir, rows, vec![tx_a.clone(), tx_b.clone()]).await;

    let unspent_a: HashSet<PublicKey> = a.iter().map(|row| row.y).collect();
    let source = Script::new(move |_, ys| {
        Ok(ys
            .iter()
            .map(|y| {
                answer(
                    *y,
                    if unspent_a.contains(y) {
                        State::Unspent
                    } else {
                        State::Spent
                    },
                )
            })
            .collect())
    });
    let report = pending_at(dir.path(), None, &source, BUDGET).await.unwrap();

    assert_eq!(report.tokens.len(), 3, "{report:#?}");
    let by_tx = |tx: &Transaction| {
        report
            .tokens
            .iter()
            .find(|token| token.transaction_id.as_deref() == Some(tx.id().to_string().as_str()))
            .unwrap_or_else(|| panic!("token for {}", tx.id()))
    };
    let token_a = by_tx(&tx_a);
    assert_eq!(
        (token_a.amount_sats, token_a.proofs, token_a.mint_state),
        (100, 3, MintState::Unspent)
    );
    assert_eq!(token_a.sent_at.as_deref(), Some("2026-08-11T15:40:02Z"));
    assert_eq!(token_a.attempt_id.as_deref(), Some("attempt-a"));
    assert_eq!(
        token_a.operation_id,
        tx_a.saga_id.map(|id| id.to_string()),
        "the send operation comes from the transaction's saga id"
    );
    let token_b = by_tx(&tx_b);
    assert_eq!(
        (
            token_b.amount_sats,
            token_b.mint_state,
            token_b.attempt_id.as_deref()
        ),
        (100, MintState::Spent, None)
    );
    let unattributed = report
        .tokens
        .iter()
        .find(|token| token.transaction_id.is_none())
        .expect("the orphan proof is listed apart");
    assert_eq!((unattributed.amount_sats, unattributed.proofs), (8, 1));
    assert_eq!(unattributed.sent_at, None);

    assert_eq!(report.mints.len(), 1);
    let mint = &report.mints[0];
    assert_eq!((mint.tokens, mint.proofs, mint.amount_sats), (3, 7, 208));
    assert_eq!(
        mint.sats,
        StateTotals {
            spent: 108,
            unspent: 100,
            pending: 0,
            unknown: 0
        }
    );
    assert!(mint.checked && mint.error.is_none());
}

#[tokio::test(flavor = "current_thread")]
async fn unattributed_proofs_group_by_their_creating_operation() {
    let dir = WalletDir::new("creator");
    let send = uuid::Uuid::new_v4();
    let mut stamped = pending_proofs(MINT, "stamped", &[2, 4]);
    for row in &mut stamped {
        row.created_by_operation = Some(send);
    }
    let mut rows = stamped;
    rows.push(proof(MINT, 1, "loose", State::PendingSpent));
    seed(&dir, rows, vec![]).await;
    let report = pending_at(dir.path(), None, &Script::all(State::Spent), BUDGET)
        .await
        .unwrap();
    let groups: Vec<(u64, Option<String>)> = report
        .tokens
        .iter()
        .map(|token| (token.amount_sats, token.operation_id.clone()))
        .collect();
    assert_eq!(groups, vec![(1, None), (6, Some(send.to_string()))]);
}

#[tokio::test(flavor = "current_thread")]
async fn proofs_are_asked_in_chunks_per_mint() {
    let dir = WalletDir::new("chunks");
    let rows: Vec<ProofInfo> = (0..(2 * CHECKSTATE_CHUNK + 7))
        .map(|i| proof(MINT, 1, &format!("chunk-{i}"), State::PendingSpent))
        .chain((0..3).map(|i| proof(OTHER_MINT, 2, &format!("other-{i}"), State::PendingSpent)))
        .collect();
    seed(&dir, rows, vec![]).await;
    let source = Script::all(State::Spent);
    let report = pending_at(dir.path(), None, &source, BUDGET).await.unwrap();

    let mut sizes = source.sizes();
    sizes.sort_unstable();
    assert_eq!(sizes, vec![3, 7, CHECKSTATE_CHUNK, CHECKSTATE_CHUNK]);
    assert_eq!((source.calls_to(MINT), source.calls_to(OTHER_MINT)), (3, 1));
    let total: u64 = report.mints.iter().map(|mint| mint.sats.spent).sum();
    assert_eq!(total, (2 * CHECKSTATE_CHUNK + 7) as u64 + 6);
    assert!(report.mints.iter().all(|mint| mint.checked));
}

#[tokio::test(flavor = "current_thread")]
async fn an_unreachable_mint_reads_unknown_and_is_asked_once() {
    let dir = WalletDir::new("dead");
    let rows: Vec<ProofInfo> = (0..(3 * CHECKSTATE_CHUNK))
        .map(|i| proof(MINT, 1, &format!("dead-{i}"), State::PendingSpent))
        .collect();
    seed(&dir, rows, vec![]).await;
    let source = Script::new(|_, _| Err("connection refused".to_owned()));
    let report = pending_at(dir.path(), None, &source, BUDGET)
        .await
        .expect("a mint failure is part of the listing, not an error");

    assert_eq!(
        source.sizes().len(),
        1,
        "a dead mint is not asked once per chunk"
    );
    let mint = &report.mints[0];
    assert!(!mint.checked);
    assert_eq!(mint.error.as_deref(), Some("connection refused"));
    assert_eq!(mint.sats.unknown, (3 * CHECKSTATE_CHUNK) as u64);
    assert!(
        report
            .tokens
            .iter()
            .all(|token| token.mint_state == MintState::Unknown)
    );
}

#[tokio::test(flavor = "current_thread")]
async fn a_partial_or_untrustworthy_answer_leaves_those_proofs_unknown() {
    let dir = WalletDir::new("partial");
    let rows = pending_proofs(MINT, "partial", &[10, 10, 10, 10]);
    let ys: Vec<PublicKey> = rows.iter().map(|row| row.y).collect();
    // Each proof is its own token, so every token's state is one proof's state.
    let transactions: Vec<Transaction> = rows
        .iter()
        .map(|row| outgoing(MINT, std::slice::from_ref(row), 1_000, None))
        .collect();
    let id_of: HashMap<PublicKey, String> = transactions
        .iter()
        .map(|transaction| (transaction.ys[0], transaction.id().to_string()))
        .collect();
    seed(&dir, rows, transactions).await;
    let stranger = SecretKey::generate().public_key();
    let (y0, y1, y2, y3) = (ys[0], ys[1], ys[2], ys[3]);
    let source = Script::new(move |_, _| {
        Ok(vec![
            answer(y0, State::Unspent),
            // y1: answered twice, differently.
            answer(y1, State::Spent),
            answer(y1, State::Unspent),
            // y2: a wallet-local state no mint sends.
            answer(y2, State::PendingSpent),
            // y3: not answered at all; a Y nobody asked about instead.
            answer(stranger, State::Unspent),
        ])
    });
    let report = pending_at(dir.path(), None, &source, BUDGET).await.unwrap();
    let state_of = |y: PublicKey| {
        report
            .tokens
            .iter()
            .find(|token| token.transaction_id.as_ref() == id_of.get(&y))
            .map(|token| token.mint_state)
    };
    assert_eq!(state_of(y0), Some(MintState::Unspent));
    assert_eq!(state_of(y1), Some(MintState::Unknown));
    assert_eq!(state_of(y2), Some(MintState::Unknown));
    assert_eq!(state_of(y3), Some(MintState::Unknown));
    let mint = &report.mints[0];
    assert!(!mint.checked);
    assert!(
        mint.error
            .as_deref()
            .is_some_and(|error| error.starts_with("partial answer")),
        "{mint:?}"
    );
    assert_eq!((mint.sats.unspent, mint.sats.unknown), (10, 30));
}

#[tokio::test(flavor = "current_thread")]
async fn the_first_failure_is_kept_and_a_mint_answering_nothing_is_not_asked_again() {
    let dir = WalletDir::new("first-failure");
    let rows: Vec<ProofInfo> = (0..(3 * CHECKSTATE_CHUNK))
        .map(|i| proof(MINT, 1, &format!("ff-{i}"), State::PendingSpent))
        .collect();
    seed(&dir, rows, vec![]).await;
    // First request: all but one answered. Second: an error. A third is never sent.
    let calls = std::sync::Arc::new(AtomicU64::new(0));
    let seen = calls.clone();
    let source = Script::new(move |_, ys| match seen.fetch_add(1, Ordering::SeqCst) {
        0 => Ok(ys[1..].iter().map(|y| answer(*y, State::Spent)).collect()),
        _ => Err("HTTP 500".to_owned()),
    });
    let report = pending_at(dir.path(), None, &source, BUDGET).await.unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    let mint = &report.mints[0];
    assert!(
        mint.error
            .as_deref()
            .is_some_and(|error| error.starts_with("partial answer")),
        "the first failure is the one reported: {mint:?}"
    );
    assert_eq!(mint.sats.spent, (CHECKSTATE_CHUNK - 1) as u64);

    // A mint that answers with nothing usable is asked once.
    let empty = Script::new(|_, _| Ok(vec![]));
    let report = pending_at(dir.path(), None, &empty, BUDGET).await.unwrap();
    assert_eq!(empty.sizes().len(), 1);
    assert_eq!(report.mints[0].sats.unknown, (3 * CHECKSTATE_CHUNK) as u64);
}

#[tokio::test(flavor = "current_thread")]
async fn a_token_with_one_unknown_proof_is_unknown_and_known_differences_are_mixed() {
    let dir = WalletDir::new("mixed");
    let mixed = pending_proofs(MINT, "mixed", &[50, 50]);
    let half = pending_proofs(MINT, "half", &[50, 50]);
    let (m0, m1, h0) = (mixed[0].y, mixed[1].y, half[0].y);
    let transactions = vec![
        outgoing(MINT, &mixed, 1, None),
        outgoing(MINT, &half, 2, None),
    ];
    seed(&dir, mixed.into_iter().chain(half).collect(), transactions).await;
    let source = Script::new(move |_, _| {
        Ok(vec![
            answer(m0, State::Spent),
            answer(m1, State::Unspent),
            answer(h0, State::Spent),
        ])
    });
    let report = pending_at(dir.path(), None, &source, BUDGET).await.unwrap();
    let states: Vec<MintState> = report.tokens.iter().map(|token| token.mint_state).collect();
    assert_eq!(states, vec![MintState::Mixed, MintState::Unknown]);
}

#[tokio::test(flavor = "current_thread")]
async fn a_used_up_budget_reads_unknown_without_asking() {
    let dir = WalletDir::new("late");
    seed(
        &dir,
        vec![proof(MINT, 5, "late", State::PendingSpent)],
        vec![],
    )
    .await;
    let source = Script::all(State::Spent);
    let report = pending_at(dir.path(), None, &source, Duration::ZERO)
        .await
        .unwrap();
    assert!(source.sizes().is_empty());
    assert_eq!(report.tokens[0].mint_state, MintState::Unknown);
    assert!(
        report.mints[0]
            .error
            .as_deref()
            .is_some_and(|error| error.contains("time budget"))
    );
}

#[tokio::test(flavor = "current_thread")]
async fn a_hanging_mint_runs_out_the_budget_without_starving_another_mint() {
    let dir = WalletDir::new("hang");
    let rows: Vec<ProofInfo> = (0..3)
        .map(|i| proof(MINT, 1, &format!("hang-{i}"), State::PendingSpent))
        .chain([proof(OTHER_MINT, 7, "healthy", State::PendingSpent)])
        .collect();
    seed(&dir, rows, vec![]).await;
    let source = Script::all(State::Unspent).hanging(MINT);
    let started = std::time::Instant::now();
    let report = pending_at(dir.path(), None, &source, Duration::from_millis(300))
        .await
        .unwrap();
    assert!(started.elapsed() < Duration::from_secs(5));
    let mint = |url: &str| {
        report
            .mints
            .iter()
            .find(|mint| mint.mint_url == url)
            .unwrap()
            .clone()
    };
    assert_eq!(mint(MINT).sats.unknown, 3);
    assert!(
        mint(MINT)
            .error
            .as_deref()
            .is_some_and(|error| error.contains("time budget"))
    );
    assert_eq!(mint(OTHER_MINT).sats.unspent, 7);
    assert!(mint(OTHER_MINT).checked);
}

#[tokio::test(flavor = "current_thread")]
async fn a_mint_filter_lists_and_asks_only_that_mint() {
    let dir = WalletDir::new("filter");
    seed(
        &dir,
        vec![
            proof(MINT, 5, "mine", State::PendingSpent),
            proof(OTHER_MINT, 7, "theirs", State::PendingSpent),
        ],
        vec![],
    )
    .await;
    let source = Script::all(State::Unspent);
    let report = pending_at(
        dir.path(),
        Some("https://other.pending.example/"),
        &source,
        BUDGET,
    )
    .await
    .unwrap();
    assert_eq!(report.mints.len(), 1);
    assert_eq!(report.mints[0].mint_url, OTHER_MINT);
    assert_eq!(report.mints[0].amount_sats, 7);
    assert_eq!(source.calls.lock().unwrap().len(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn nothing_pending_asks_no_mint() {
    let dir = WalletDir::new("nothing");
    seed(
        &dir,
        vec![proof(MINT, 5, "spendable", State::Unspent)],
        vec![],
    )
    .await;
    let source = Script::all(State::Spent);
    let report = pending_at(dir.path(), None, &source, BUDGET).await.unwrap();
    assert_eq!(report, PendingReport::default());
    assert!(source.sizes().is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn a_nostr_mint_is_not_asked_over_the_network() {
    let mint = MintUrl::from_str(
        "nostr://npub1sg6plzptd64u62a878hep2kev88swjh3tw00gjsfl8f237lmu63q0uf63m",
    )
    .expect("nostr mint url");
    let reply = MintCheckState::new()
        .check_state(&mint, vec![SecretKey::generate().public_key()])
        .await;
    assert_eq!(
        reply.expect_err("nostr mint is not checked"),
        "nostr:// mint: not checked by this listing"
    );
}

#[test]
fn json_lists_unredeemed_tokens_and_counts_the_hidden_spent_ones() {
    let token = |state: MintState, id: &str| PendingToken {
        mint_url: MINT.to_owned(),
        transaction_id: Some(id.to_owned()),
        sent_at_unix: Some(1_786_462_802),
        sent_at: Some(utc_timestamp(1_786_462_802)),
        amount_sats: 100,
        proofs: 3,
        mint_state: state,
        proof_states: StateTotals::default(),
        attempt_id: None,
        operation_id: None,
    };
    let report = PendingReport {
        mints: vec![MintPending {
            mint_url: MINT.to_owned(),
            tokens: 3,
            proofs: 9,
            amount_sats: 300,
            sats: StateTotals {
                spent: 200,
                unspent: 100,
                pending: 0,
                unknown: 0,
            },
            checked: true,
            error: None,
        }],
        tokens: vec![
            token(MintState::Spent, "s1"),
            token(MintState::Unspent, "u1"),
            token(MintState::Spent, "s2"),
        ],
    };
    let shown = report.to_json(false);
    assert_eq!(shown["spent_tokens_hidden"], 2);
    assert_eq!(shown["tokens"].as_array().unwrap().len(), 1);
    let listed = &shown["tokens"][0];
    for key in [
        "mint_url",
        "transaction_id",
        "sent_at_unix",
        "sent_at",
        "amount_sats",
        "proofs",
        "mint_state",
        "proof_states",
        "attempt_id",
        "operation_id",
    ] {
        assert!(
            listed.get(key).is_some(),
            "token field {key} missing: {listed}"
        );
    }
    assert_eq!(listed["mint_state"], "unspent");
    assert_eq!(listed["sent_at"], "2026-08-11T15:40:02Z");
    let mint = &shown["mints"][0];
    for key in [
        "mint_url",
        "tokens",
        "proofs",
        "amount_sats",
        "sats",
        "checked",
        "error",
    ] {
        assert!(mint.get(key).is_some(), "mint field {key} missing: {mint}");
    }
    assert_eq!(mint["sats"]["unspent"], 100);

    let all = report.to_json(true);
    assert_eq!(all["spent_tokens_hidden"], 0);
    assert_eq!(all["tokens"].as_array().unwrap().len(), 3);
}

#[test]
fn utc_timestamps() {
    assert_eq!(utc_timestamp(0), "1970-01-01T00:00:00Z");
    assert_eq!(utc_timestamp(951_782_400), "2000-02-29T00:00:00Z");
    assert_eq!(utc_timestamp(1_786_462_802), "2026-08-11T15:40:02Z");
    assert_eq!(utc_timestamp(1_786_554_029), "2026-08-12T17:00:29Z");
}

/// Every row of every table, as text: the whole database content.
fn snapshot(path: &Path) -> Vec<String> {
    let conn =
        rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .expect("open read-only");
    let tables: Vec<String> = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let mut rows = Vec::new();
    for table in tables {
        let mut statement = conn
            .prepare(&format!("SELECT * FROM \"{table}\" ORDER BY 1"))
            .unwrap();
        let columns = statement.column_count();
        let mut query = statement.query([]).unwrap();
        while let Some(row) = query.next().unwrap() {
            let values: Vec<String> = (0..columns)
                .map(|i| format!("{:?}", row.get::<_, rusqlite::types::Value>(i).unwrap()))
                .collect();
            rows.push(format!("{table}: {}", values.join(" | ")));
        }
    }
    rows
}

#[tokio::test(flavor = "current_thread")]
async fn the_listing_writes_nothing_to_the_wallet_database() {
    let dir = WalletDir::new("no-write");
    let sent = pending_proofs(MINT, "nw", &[4, 32, 64]);
    let tx = outgoing(MINT, &sent, 1_786_462_802, Some("a"));
    let mut rows = sent;
    rows.push(proof(MINT, 2, "nw-spent", State::Spent));
    rows.push(proof(MINT, 8, "nw-unspent", State::Unspent));
    seed(&dir, rows, vec![tx]).await;
    let before = snapshot(&dir.db());
    assert!(before.iter().any(|row| row.starts_with("proof: ")));

    // Spent at the mint: exactly what a finalise pass (#314) would act on, and this must not.
    let spent = Script::all(State::Spent);
    let report = pending_at(dir.path(), None, &spent, BUDGET).await.unwrap();
    assert_eq!(report.tokens[0].mint_state, MintState::Spent);
    // A dead mint too.
    let dead = Script::new(|_, _| Err("down".to_owned()));
    let report = pending_at(dir.path(), None, &dead, BUDGET).await.unwrap();
    assert_eq!(report.tokens[0].mint_state, MintState::Unknown);

    assert_eq!(
        snapshot(&dir.db()),
        before,
        "the listing changed the wallet database"
    );
}

/// A send that failed after its row was written, then the same proof sent again: two rows list the
/// proof, and the token belongs to the live one.
#[tokio::test(flavor = "current_thread")]
async fn a_failed_send_never_claims_a_proof_from_the_live_one() {
    let dir = WalletDir::new("failed-row");
    let sent = pending_proofs(MINT, "fr", &[8]);
    let mut failed = outgoing(MINT, &sent, 1_000, Some("failed"));
    failed.status = TransactionStatus::Failed;
    let live = outgoing(MINT, &sent, 2_000, Some("live"));
    seed(&dir, sent, vec![failed, live.clone()]).await;
    let source = Script::all(State::Unspent);
    let report = pending_at(dir.path(), None, &source, BUDGET).await.unwrap();
    assert_eq!(report.tokens.len(), 1);
    assert_eq!(report.tokens[0].transaction_id, Some(live.id().to_string()));
}

/// This read never migrates. A wallet last opened before cdk 0.18 has no `status` column, and it
/// still lists.
#[tokio::test(flavor = "current_thread")]
async fn a_wallet_not_migrated_to_the_status_column_still_lists() {
    let dir = WalletDir::new("no-status");
    let sent = pending_proofs(MINT, "ns", &[8]);
    let tx = outgoing(MINT, &sent, 1_000, None);
    seed(&dir, sent, vec![tx.clone()]).await;
    rusqlite::Connection::open(dir.db())
        .unwrap()
        .execute_batch("ALTER TABLE transactions DROP COLUMN status")
        .unwrap();
    let source = Script::all(State::Unspent);
    let report = pending_at(dir.path(), None, &source, BUDGET).await.unwrap();
    assert_eq!(report.tokens[0].transaction_id, Some(tx.id().to_string()));
}

/// The database is opened read-only: a wallet file nobody may write to still lists.
#[tokio::test(flavor = "current_thread")]
async fn a_read_only_wallet_file_still_lists() {
    use std::os::unix::fs::PermissionsExt;
    let dir = WalletDir::new("read-only");
    let sent = pending_proofs(MINT, "ro", &[4, 32, 64]);
    let tx = outgoing(MINT, &sent, 1_786_462_802, None);
    seed(&dir, sent, vec![tx]).await;
    // Fold the WAL into the main file and leave journal mode as cdk set it.
    {
        let conn = rusqlite::Connection::open(dir.db()).unwrap();
        conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
            .unwrap();
    }
    let file = std::fs::metadata(dir.db()).unwrap();
    let mut readonly = file.permissions();
    readonly.set_mode(0o444);
    std::fs::set_permissions(dir.db(), readonly).unwrap();
    let report = pending_at(dir.path(), None, &Script::all(State::Unspent), BUDGET)
        .await
        .expect("a read-only file lists");
    assert_eq!(report.tokens.len(), 1);
    assert_eq!(report.tokens[0].mint_state, MintState::Unspent);
    assert_eq!(report.tokens[0].amount_sats, 100);
}

#[tokio::test(flavor = "current_thread")]
async fn a_wallet_without_a_database_lists_nothing_and_creates_none() {
    let dir = WalletDir::new("no-db");
    assert!(!dir.db().exists());
    let source = Script::all(State::Spent);
    let report = pending_at(dir.path(), None, &source, BUDGET).await.unwrap();
    assert_eq!(report, PendingReport::default());
    assert!(
        !dir.db().exists(),
        "a read-only listing created the wallet database"
    );
    // A wallet path that cannot be reached (here: under a regular file) is an error, not empty.
    let file = dir.path().join("not-a-directory");
    std::fs::write(&file, b"").unwrap();
    assert!(pending_at(&file, None, &source, BUDGET).await.is_err());
    let missing = dir.path().join("no-such-home").join("wallet");
    let report = pending_at(&missing, None, &source, BUDGET).await.unwrap();
    assert_eq!(report, PendingReport::default());
    assert!(!missing.exists());
}
