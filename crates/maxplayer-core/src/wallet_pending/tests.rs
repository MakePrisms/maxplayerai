//! Unit tests for [`super`]: token grouping, NUT-07 chunking, `unknown` on any missing answer, the
//! JSON shape, and that the listing writes nothing to the wallet database.

use std::collections::HashMap;
use std::str::FromStr;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use cashu::secret::Secret;
use cashu::{Amount, Id, Proof, ProofState, SecretKey};
use cdk::wallet::types::{ProofInfo, Transaction, TransactionDirection, TransactionId};
use cdk_sqlite::wallet::WalletSqliteDatabase;

use super::*;

static NEXT: AtomicU64 = AtomicU64::new(0);

const MINT: &str = "https://mint.pending.example";
const OTHER_MINT: &str = "https://other.pending.example";
const KEYSET: &str = "009a1f293253e41e";

fn temp_root(label: &str) -> std::path::PathBuf {
    let id = NEXT.fetch_add(1, Ordering::SeqCst);
    std::env::temp_dir().join(format!(
        "maxplayer-wallet-pending-{label}-{}-{id}",
        std::process::id()
    ))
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

fn outgoing(mint: &str, rows: &[&ProofInfo], timestamp: u64, attempt: Option<&str>) -> Transaction {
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
    }
}

/// A scripted mint: answers each request with `answer` and records the size of every request.
struct Script {
    calls: Mutex<Vec<(String, usize)>>,
    answer: Box<dyn Fn(&[PublicKey]) -> Result<Vec<ProofState>, String> + Send + Sync>,
}

impl Script {
    fn new(
        answer: impl Fn(&[PublicKey]) -> Result<Vec<ProofState>, String> + Send + Sync + 'static,
    ) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            answer: Box::new(answer),
        }
    }

    /// Every requested proof reads `state`.
    fn all(state: State) -> Self {
        Self::new(move |ys| Ok(ys.iter().map(|y| answer(*y, state)).collect()))
    }

    fn sizes(&self) -> Vec<usize> {
        self.calls.lock().unwrap().iter().map(|(_, n)| *n).collect()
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
        self.calls
            .lock()
            .unwrap()
            .push((mint_url.to_string(), ys.len()));
        let reply = (self.answer)(&ys);
        Box::pin(async move { reply })
    }
}

async fn memory_store() -> WalletSqliteDatabase {
    cdk_sqlite::wallet::memory::empty()
        .await
        .expect("memory store")
}

const BUDGET: Duration = Duration::from_secs(30);

#[tokio::test(flavor = "current_thread")]
async fn proofs_group_into_tokens_by_their_outgoing_transaction() {
    let store = memory_store().await;
    // Two 100-sat tokens (4 + 32 + 64), as the issue measured, plus one proof no transaction lists.
    let a: Vec<ProofInfo> = [4, 32, 64]
        .iter()
        .enumerate()
        .map(|(i, amount)| proof(MINT, *amount, &format!("a-{i}"), State::PendingSpent))
        .collect();
    let b: Vec<ProofInfo> = [4, 32, 64]
        .iter()
        .enumerate()
        .map(|(i, amount)| proof(MINT, *amount, &format!("b-{i}"), State::PendingSpent))
        .collect();
    let orphan = proof(MINT, 8, "orphan", State::PendingSpent);
    // Rows in other states are not this listing's business.
    let spendable = proof(MINT, 16, "spendable", State::Unspent);
    let mut rows = a.clone();
    rows.extend(b.clone());
    rows.extend([orphan.clone(), spendable]);
    store.update_proofs(rows, vec![]).await.unwrap();
    let tx_a = outgoing(
        MINT,
        &a.iter().collect::<Vec<_>>(),
        1_786_462_802,
        Some("attempt-a"),
    );
    let tx_b = outgoing(MINT, &b.iter().collect::<Vec<_>>(), 1_786_466_402, None);
    store.add_transaction(tx_a.clone()).await.unwrap();
    store.add_transaction(tx_b.clone()).await.unwrap();

    let unspent_a: HashSet<PublicKey> = a.iter().map(|row| row.y).collect();
    let source = Script::new(move |ys| {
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
    let report = pending_report(&store, None, &source, BUDGET).await.unwrap();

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
async fn proofs_are_asked_in_chunks_per_mint() {
    let store = memory_store().await;
    let rows: Vec<ProofInfo> = (0..(2 * CHECKSTATE_CHUNK + 7))
        .map(|i| proof(MINT, 1, &format!("chunk-{i}"), State::PendingSpent))
        .chain((0..3).map(|i| proof(OTHER_MINT, 2, &format!("other-{i}"), State::PendingSpent)))
        .collect();
    store.update_proofs(rows, vec![]).await.unwrap();
    let source = Script::all(State::Spent);
    let report = pending_report(&store, None, &source, BUDGET).await.unwrap();

    let mut sizes = source.sizes();
    sizes.sort_unstable();
    assert_eq!(sizes, vec![3, 7, CHECKSTATE_CHUNK, CHECKSTATE_CHUNK]);
    assert!(
        source
            .calls
            .lock()
            .unwrap()
            .iter()
            .all(|(mint, n)| *n <= CHECKSTATE_CHUNK
                && (mint.starts_with(MINT) || mint.starts_with(OTHER_MINT)))
    );
    let total: u64 = report.mints.iter().map(|mint| mint.sats.spent).sum();
    assert_eq!(total, (2 * CHECKSTATE_CHUNK + 7) as u64 + 6);
    assert!(report.mints.iter().all(|mint| mint.checked));
}

#[tokio::test(flavor = "current_thread")]
async fn an_unreachable_mint_reads_unknown_and_is_asked_once() {
    let store = memory_store().await;
    let rows: Vec<ProofInfo> = (0..(3 * CHECKSTATE_CHUNK))
        .map(|i| proof(MINT, 1, &format!("dead-{i}"), State::PendingSpent))
        .collect();
    store.update_proofs(rows, vec![]).await.unwrap();
    let source = Script::new(|_| Err("connection refused".to_owned()));
    let report = pending_report(&store, None, &source, BUDGET)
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
    let store = memory_store().await;
    let rows: Vec<ProofInfo> = (0..4)
        .map(|i| proof(MINT, 10, &format!("partial-{i}"), State::PendingSpent))
        .collect();
    let ys: Vec<PublicKey> = rows.iter().map(|row| row.y).collect();
    // Each proof is its own token, so every token's state is one proof's state.
    for row in &rows {
        store
            .add_transaction(outgoing(MINT, &[row], 1_000, None))
            .await
            .unwrap();
    }
    store.update_proofs(rows, vec![]).await.unwrap();
    let stranger = SecretKey::generate().public_key();
    let (y0, y1, y2, y3) = (ys[0], ys[1], ys[2], ys[3]);
    let source = Script::new(move |_| {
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
    let report = pending_report(&store, None, &source, BUDGET).await.unwrap();
    let state_of = |y: PublicKey| {
        report
            .tokens
            .iter()
            .find(|token| {
                token.transaction_id.as_deref()
                    == Some(TransactionId::new(vec![y]).to_string().as_str())
            })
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
async fn a_token_with_one_unknown_proof_is_unknown_and_known_differences_are_mixed() {
    let store = memory_store().await;
    let mixed: Vec<ProofInfo> = (0..2)
        .map(|i| proof(MINT, 50, &format!("mixed-{i}"), State::PendingSpent))
        .collect();
    let half: Vec<ProofInfo> = (0..2)
        .map(|i| proof(MINT, 50, &format!("half-{i}"), State::PendingSpent))
        .collect();
    store
        .add_transaction(outgoing(MINT, &mixed.iter().collect::<Vec<_>>(), 1, None))
        .await
        .unwrap();
    store
        .add_transaction(outgoing(MINT, &half.iter().collect::<Vec<_>>(), 2, None))
        .await
        .unwrap();
    let (m0, m1, h0) = (mixed[0].y, mixed[1].y, half[0].y);
    store
        .update_proofs(mixed.into_iter().chain(half).collect(), vec![])
        .await
        .unwrap();
    let source = Script::new(move |_| {
        Ok(vec![
            answer(m0, State::Spent),
            answer(m1, State::Unspent),
            answer(h0, State::Spent),
        ])
    });
    let report = pending_report(&store, None, &source, BUDGET).await.unwrap();
    let states: Vec<MintState> = report.tokens.iter().map(|token| token.mint_state).collect();
    assert_eq!(states, vec![MintState::Mixed, MintState::Unknown]);
}

#[tokio::test(flavor = "current_thread")]
async fn a_used_up_budget_reads_unknown_without_asking() {
    let store = memory_store().await;
    store
        .update_proofs(vec![proof(MINT, 5, "late", State::PendingSpent)], vec![])
        .await
        .unwrap();
    let source = Script::all(State::Spent);
    let report = pending_report(&store, None, &source, Duration::ZERO)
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
async fn a_mint_filter_lists_and_asks_only_that_mint() {
    let store = memory_store().await;
    store
        .update_proofs(
            vec![
                proof(MINT, 5, "mine", State::PendingSpent),
                proof(OTHER_MINT, 7, "theirs", State::PendingSpent),
            ],
            vec![],
        )
        .await
        .unwrap();
    let source = Script::all(State::Unspent);
    let report = pending_report(&store, Some(OTHER_MINT), &source, BUDGET)
        .await
        .unwrap();
    assert_eq!(report.mints.len(), 1);
    assert_eq!(report.mints[0].mint_url, OTHER_MINT);
    assert_eq!(report.mints[0].amount_sats, 7);
    assert_eq!(source.calls.lock().unwrap().len(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn nothing_pending_asks_no_mint() {
    let store = memory_store().await;
    store
        .update_proofs(vec![proof(MINT, 5, "spendable", State::Unspent)], vec![])
        .await
        .unwrap();
    let source = Script::all(State::Spent);
    let report = pending_report(&store, None, &source, BUDGET).await.unwrap();
    assert_eq!(report, PendingReport::default());
    assert!(source.sizes().is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn a_nostr_mint_is_not_asked_over_the_network() {
    let mint = MintUrl::from_str(
        "nostr://npub1sg6plzptd64u62a878hep2kev88swjh3tw00gjsfl8f237lmu63q0uf63m",
    )
    .expect("nostr mint url");
    let reply = MintCheckState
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
fn snapshot(path: &std::path::Path) -> Vec<String> {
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
    let root = temp_root("no-write");
    let _ = std::fs::remove_dir_all(&root);
    let home = crate::home::bootstrap(&root).expect("bootstrap");
    let path = crate::wallet_ops::sqlite_path(&home.wallet_dir);
    {
        let store = WalletSqliteDatabase::new(path.clone()).await.unwrap();
        let sent: Vec<ProofInfo> = [4, 32, 64]
            .iter()
            .enumerate()
            .map(|(i, amount)| proof(MINT, *amount, &format!("nw-{i}"), State::PendingSpent))
            .collect();
        let tx = outgoing(
            MINT,
            &sent.iter().collect::<Vec<_>>(),
            1_786_462_802,
            Some("a"),
        );
        let mut rows = sent;
        rows.push(proof(MINT, 2, "nw-spent", State::Spent));
        rows.push(proof(MINT, 8, "nw-unspent", State::Unspent));
        store.update_proofs(rows, vec![]).await.unwrap();
        store.add_transaction(tx).await.unwrap();
    }
    let before = snapshot(&path);
    assert!(before.iter().any(|row| row.starts_with("proof: ")));

    // Spent at the mint: exactly what a finalise pass (#314) would act on, and this must not.
    let spent = Script::all(State::Spent);
    let report = pending_async(&home, None, &spent, BUDGET).await.unwrap();
    assert_eq!(report.tokens[0].mint_state, MintState::Spent);
    // A dead mint too.
    let dead = Script::new(|_| Err("down".to_owned()));
    let report = pending_async(&home, None, &dead, BUDGET).await.unwrap();
    assert_eq!(report.tokens[0].mint_state, MintState::Unknown);

    assert_eq!(
        snapshot(&path),
        before,
        "the listing changed the wallet database"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test(flavor = "current_thread")]
async fn a_home_without_a_wallet_database_lists_nothing_and_creates_none() {
    let root = temp_root("no-db");
    let _ = std::fs::remove_dir_all(&root);
    let home = crate::home::bootstrap(&root).expect("bootstrap");
    let path = crate::wallet_ops::sqlite_path(&home.wallet_dir);
    assert!(!path.exists());
    let source = Script::all(State::Spent);
    let report = pending_async(&home, None, &source, BUDGET).await.unwrap();
    assert_eq!(report, PendingReport::default());
    assert!(
        !path.exists(),
        "a read-only listing created the wallet database"
    );
    let _ = std::fs::remove_dir_all(&root);
}
