//! The buyer's durable application state: `$MAXPLAYER_HOME/buyer.sqlite`.
//!
//! Opened only by the daemon (guaranteed single-owner by the home lock). This is
//! the state home the later phases build on — the reservation ledger, payment
//! attempts, and lifecycle tables all land here. Step 1 ships the minimal shell:
//! a `buyer_meta` schema-version row and a `jobs` stub table, in WAL mode with
//! foreign keys and `synchronous=FULL` so the money-adjacent state that follows
//! inherits crash-safe defaults from day one.
//!
//! `rusqlite`'s [`Connection`] is `Send` but not `Sync`; the store keeps it behind
//! a mutex and callers reach it from the async runtime via `spawn_blocking`.

use std::path::Path;
use std::sync::{Arc, Mutex};

use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};

use super::reservations::{
    available_breakdown, compute_available, Converted, Dispositions, JobDisposition, MintCeiling,
    ReconcileReport, Released, Reserved, ReservationState, ReserveRefused,
};

/// Current on-disk schema version.
///
/// - v1 — the daemon shell: `buyer_meta` + `jobs` stub (#131).
/// - v2 — the reservation ledger: the `reservations` table (#123). Upgrade is forward-only and
///   additive (a new `CREATE TABLE IF NOT EXISTS` + a monotone version bump); a v1 DB opened by a
///   v2 binary gains the table and the version moves to 2 with no data migration.
/// - v3 — the pending-award intents: the `pending_awards` table (#126/#127 background auto-award).
///   One row per posted job the daemon still owes an award; re-armed on restart. Same additive
///   forward-only upgrade.
/// - v4 — the published-award record: the `awards` table. `pending_awards` tracks the INTENT and
///   its state; this records the award the buyer actually published, keyed by job, carrying the
///   3405 event id. Same additive forward-only upgrade.
/// - v5 — award attribution (#261): nullable `agent_used` / `model_used` on `awards`, written at
///   settlement from the accepted result's seller-claimed exec-metadata. Truth-only: NULL until a
///   delivery settles (an undelivered award has no earner), never the requested harness written
///   upfront. Additive columns via [`BuyerStore::migrate`].
/// - v6 — the award attempt outbox (#322): `award_attempts` pins the SIGNED award event (bytes and
///   all) before the first send, so a retry re-sends the identical event instead of re-selecting a
///   claim and minting a new one. One row per job, ever — the PK is the "never award twice"
///   invariant made structural. Additive table; created by `init_schema` on open.
/// - v7 — per-mint reservation ceilings (#1076): nullable `source_mint` on `reservations`, the mint
///   the reservation was checked against and will be funded from. NULL (every pre-v7 row) counts
///   against the default mint, which is what those rows were checked against. Additive column via
///   [`BuyerStore::migrate`].
/// - v8 — durable MCP post preparation handles and request deduplication (#1095).
/// - v9 — session jobs (docs/specs/session-jobs.md §8.1): `sessions` (per-job cap and state) and
///   `session_turns` (the write-once signed follow-up per turn, its reservation key and result).
///   Additive tables; both stay empty while `[sessions] enabled = false`.
/// - v10 — the swarm engine (docs/specs/swarm.md §7.1): `swarms`, `swarm_jobs`, `swarm_tasks`,
///   `swarm_sessions`. Additive tables; all stay empty while `[swarm] enabled = false`.
/// - v11 — seller-reported failures: `seller_failures`, the reason code and (cleaned, capped)
///   reason text of the seller FEEDBACK that failed turn 1 of a job or one of its later turns, so
///   `get_job`, the swarm engine and the log can say why. Additive table; created on open.
/// - v12 — `swarm_tasks.new_job_note`: why a task that would have ridden a session went out as a
///   new job, kept on the task instead of read back out of its outcome text. Additive nullable
///   column via [`BuyerStore::migrate`] (NULL: no note, every pre-v12 task).
pub const SCHEMA_VERSION: i64 = 12;

/// Why the awarded seller failed a turn: its feedback's `reason_code` tag and its reason text
/// (seller-authored, untrusted, cleaned by [`crate::job_lifecycle::clean_seller_reason`]; `None`
/// until it is read, and for a private job whose encrypted content never arrived).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SellerFailure {
    pub reason_code: String,
    pub reason: Option<String>,
    /// The FEEDBACK event the failure was read from.
    pub feedback_id: String,
}

pub(crate) mod preparations;
pub(crate) mod swarm;

/// A cloneable handle to the daemon-owned SQLite state.
#[derive(Clone)]
pub struct BuyerStore {
    conn: Arc<Mutex<Connection>>,
}

/// One buyer-side session turn (§8.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuyerTurn {
    pub followup_id: String,
    pub job_id: String,
    pub turn: u32,
    pub event_json: String,
    pub amount_sats: u64,
    pub deadline_unix: u64,
    pub result_id: Option<String>,
    pub state: String,
}

const TURN_COLUMNS: &str =
    "followup_id, job_id, turn, event_json, amount_sats, deadline_unix, result_id, state";

fn turn_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<BuyerTurn> {
    Ok(BuyerTurn {
        followup_id: r.get(0)?,
        job_id: r.get(1)?,
        turn: r.get(2)?,
        event_json: r.get(3)?,
        amount_sats: r.get::<_, i64>(4)? as u64,
        deadline_unix: r.get::<_, i64>(5)? as u64,
        result_id: r.get(6)?,
        state: r.get(7)?,
    })
}

fn read_turn(conn: &Connection, followup_id: &str) -> Result<Option<BuyerTurn>, StoreError> {
    Ok(conn
        .query_row(
            &format!("SELECT {TURN_COLUMNS} FROM session_turns WHERE followup_id = ?1"),
            [followup_id],
            turn_from_row,
        )
        .optional()?)
}

/// Store open / query failure.
#[derive(Debug)]
pub struct StoreError(pub String);

impl std::fmt::Display for StoreError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "buyer store error: {}", self.0)
    }
}

impl std::error::Error for StoreError {}

impl From<rusqlite::Error> for StoreError {
    fn from(value: rusqlite::Error) -> Self {
        Self(value.to_string())
    }
}

/// A point-in-time view of the store for `status`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HealthSnapshot {
    pub schema_version: i64,
    pub started_at_unix: i64,
    pub jobs: i64,
}

impl BuyerStore {
    /// Open (creating if absent) the state DB at `path` with WAL + crash-safe pragmas
    /// and ensure the schema is present.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        let conn = Connection::open(path.as_ref())?;
        // WAL for concurrent reads alongside the single writer; FULL sync + FK
        // enforcement because this DB will hold money-adjacent ledger state. A
        // bounded busy timeout avoids an immediate SQLITE_BUSY under contention.
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "FULL")?;
        conn.pragma_update(None, "foreign_keys", true)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        Self::init_schema(&conn)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    fn init_schema(conn: &Connection) -> Result<(), StoreError> {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS post_preparations (
                 handle TEXT PRIMARY KEY,
                 fingerprint TEXT NOT NULL,
                 response TEXT,
                 failed INTEGER NOT NULL DEFAULT 0,
                 offer_id TEXT,
                 completed_at INTEGER
             );
             CREATE TABLE IF NOT EXISTS buyer_meta (
                 key   TEXT PRIMARY KEY,
                 value TEXT NOT NULL
             );
             -- Lifecycle table stub. Later phases add reservation/attempt columns
             -- and the state machine; step 1 only proves the DB is the daemon's.
             CREATE TABLE IF NOT EXISTS jobs (
                 job_id          TEXT PRIMARY KEY,
                 status          TEXT NOT NULL,
                 created_at_unix INTEGER NOT NULL
             );
             -- v2: the reservation ledger. One row per job (job_id UNIQUE via PRIMARY KEY);
             -- `state` is the reservation lifecycle; `reserved` is the ONLY state counted toward
             -- the in-flight `reserved` term. The CHECK freezes the state domain at the DB.
             CREATE TABLE IF NOT EXISTS reservations (
                 job_id          TEXT PRIMARY KEY,
                 amount_sats     INTEGER NOT NULL CHECK (amount_sats >= 0),
                 state           TEXT NOT NULL CHECK (state IN ('reserved','spent','released')),
                 created_at_unix INTEGER NOT NULL,
                 updated_at_unix INTEGER NOT NULL,
                 -- v7 (#1076): the funding mint this reservation was checked against. NULL =
                 -- written before per-mint ceilings (or by the pooled check); counts against the
                 -- default mint.
                 source_mint     TEXT
             );
             -- v3: pending auto-award intents. One row per posted job the daemon still owes an
             -- award. `pending` = awaiting a payable claim; `awarded` = a 3405 was published;
             -- `parked` = could not award (reason surfaced). Re-armed on restart so a job posted
             -- before a crash still gets its award with zero manual commands.
             CREATE TABLE IF NOT EXISTS pending_awards (
                 job_id          TEXT PRIMARY KEY,
                 max_sats        INTEGER NOT NULL CHECK (max_sats >= 0),
                 harness         TEXT,
                 model           TEXT,
                 state           TEXT NOT NULL CHECK (state IN ('pending','awarded','parked')),
                 reason          TEXT,
                 created_at_unix INTEGER NOT NULL,
                 updated_at_unix INTEGER NOT NULL
             );
             -- v4: the awards the buyer actually PUBLISHED, one row per job, written at publish
             -- time from the single reserve-then-award seam. `pending_awards.state='awarded'` says
             -- the intent completed; this says WHICH 3405 carries it. Held locally so the delivery
             -- watcher and the boot re-check can enumerate awarded-but-unsettled work from durable
             -- state alone — no relay round-trip on the boot path, which is already the tightest
             -- deadline the daemon has.
             CREATE TABLE IF NOT EXISTS awards (
                 job_id          TEXT PRIMARY KEY,
                 claim_id        TEXT NOT NULL,
                 award_event_id  TEXT NOT NULL,
                 seller_pubkey   TEXT NOT NULL,
                 amount_sats     INTEGER NOT NULL CHECK (amount_sats >= 0),
                 awarded_at_unix INTEGER NOT NULL,
                 -- v5 (#261): who EARNED the payment, written at settlement from the accepted
                 -- result's seller-claimed exec-metadata. NULL until a delivery settles — an
                 -- undelivered award has no earner, and a request is not an attribution. Both
                 -- are seller-attested claims (the buyer cannot observe the seller's process),
                 -- the same trust class as everything else read off the claim.
                 --
                 -- Vocabulary: agent_used carries the result's RESOLVED harness id (e.g.
                 -- 'claude-agent-acp' — see seller_exec::harness_and_transport), while
                 -- pending_awards.harness records the operator's requested preset LABEL (e.g.
                 -- 'claude'). Relate the two through harness_and_transport, never by string
                 -- equality — an equality join would flag every honest built-in-preset job.
                 agent_used      TEXT,
                 model_used      TEXT
             );
             -- v6 (#322): the award attempt outbox. The awards table above records an award we
             -- BELIEVE published; this row exists from the moment an award is SIGNED, before the
             -- first send, and pins the exact signed bytes. A publish error is ambiguous (a lost
             -- OK is indistinguishable from a rejected event, and the seller executes off the
             -- relay's copy either way — the #322 burn), so retries re-send `event_json` verbatim:
             -- the event id is a content hash, the relay dedups, and no retry can ever name a
             -- different claim. job_id PRIMARY KEY is the invariant: one offer, at most one award
             -- attempt, ever.
             --
             -- state: 'pending'  = signed; the relay has neither acked nor refused it yet.
             --        'confirmed' = the relay acked it (or a probe found it) — it is PUBLIC.
             --        'refused'  = the relay explicitly rejected the EVENT (OK:false), or the
             --                     offer deadline passed with the award confirmed absent; nothing
             --                     is public and nothing may be published for this job again.
             CREATE TABLE IF NOT EXISTS award_attempts (
                 job_id              TEXT PRIMARY KEY,
                 claim_id            TEXT NOT NULL,
                 seller_pubkey       TEXT NOT NULL,
                 award_event_id      TEXT NOT NULL,
                 event_json          TEXT NOT NULL,
                 amount_sats         INTEGER NOT NULL CHECK (amount_sats >= 0),
                 quoted_mints_json   TEXT NOT NULL DEFAULT '[]',
                 offer_deadline_unix INTEGER NOT NULL,
                 -- How many transmissions have ever been STARTED for this event, incremented
                 -- durably BEFORE each send. Load-bearing for refusals: an explicit OK:false is
                 -- proof the relay stored nothing ONLY for the event's first transmission — on a
                 -- re-send it proves nothing about the earlier sends whose verdicts were lost
                 -- (policy drift, relay churn), so a re-send refusal must never release funds.
                 -- A crash between the increment and the socket write inflates the count, which
                 -- only makes later verdicts MORE conservative — the safe direction.
                 send_count          INTEGER NOT NULL DEFAULT 0,
                 -- The relay these bytes were pinned for, frozen from config at pin time. Every
                 -- later send AND every presence probe targets this URL, not live config, so an
                 -- operator repointing relay_url cannot make the resolution interrogate a relay
                 -- the bytes never went to.
                 relay_url           TEXT NOT NULL DEFAULT '',
                 state               TEXT NOT NULL CHECK (state IN ('pending','confirmed','refused')),
                 detail              TEXT,
                 created_at_unix     INTEGER NOT NULL,
                 updated_at_unix     INTEGER NOT NULL
             );
             -- v9 session jobs. Turn 1 is the job itself (no session_turns row).
             CREATE TABLE IF NOT EXISTS sessions (
                 job_id           TEXT PRIMARY KEY,
                 session_cap_sats INTEGER NOT NULL CHECK (session_cap_sats >= 0),
                 state            TEXT NOT NULL CHECK (state IN ('open','closed','expired')),
                 updated_at_unix  INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS session_turns (
                 followup_id     TEXT PRIMARY KEY,
                 job_id          TEXT NOT NULL,
                 turn            INTEGER NOT NULL CHECK (turn >= 2),
                 event_json      TEXT NOT NULL,
                 amount_sats     INTEGER NOT NULL CHECK (amount_sats >= 0),
                 deadline_unix   INTEGER NOT NULL,
                 result_id       TEXT,
                 state           TEXT NOT NULL CHECK (state IN
                     ('pending','sent','delivered','collected','refused','no_response')),
                 created_at_unix INTEGER NOT NULL,
                 updated_at_unix INTEGER NOT NULL
             );
             -- v11: keyed by the job id (turn 1) or the follow-up id (turn >= 2).
             CREATE TABLE IF NOT EXISTS seller_failures (
                 key             TEXT PRIMARY KEY,
                 job_id          TEXT NOT NULL,
                 reason_code     TEXT NOT NULL,
                 reason          TEXT,
                 feedback_id     TEXT NOT NULL,
                 created_at_unix INTEGER NOT NULL
             );",
        )?;
        conn.execute_batch(swarm::SCHEMA)?;
        Self::migrate(conn)?;
        // Forward-only, monotone schema-version bump. A fresh DB is stamped at SCHEMA_VERSION; a
        // pre-existing lower version is upgraded to it; a (hypothetical) higher version is left
        // untouched (never downgraded). Idempotent on repeated opens.
        conn.execute(
            "INSERT INTO buyer_meta (key, value) VALUES ('schema_version', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value
             WHERE CAST(buyer_meta.value AS INTEGER) < CAST(excluded.value AS INTEGER)",
            [SCHEMA_VERSION.to_string()],
        )?;
        Ok(())
    }

    /// Bring a store created by an older binary up to [`SCHEMA_VERSION`]. `CREATE TABLE IF NOT
    /// EXISTS` never alters a table that already exists, so a column added to the schema above
    /// reaches existing stores only through here. Every step is ADDITIVE and idempotent — a
    /// nullable column whose absence reads the same as its default (the seller store's pattern).
    fn migrate(conn: &Connection) -> Result<(), StoreError> {
        // v5 (#261): settlement-time award attribution.
        if !Self::column_exists(conn, "awards", "agent_used")? {
            conn.execute_batch("ALTER TABLE awards ADD COLUMN agent_used TEXT;")?;
        }
        if !Self::column_exists(conn, "awards", "model_used")? {
            conn.execute_batch("ALTER TABLE awards ADD COLUMN model_used TEXT;")?;
        }
        // v6 (#322) columns added during the same unreleased cycle as the table itself: a store
        // created by an earlier v6 build gains them here; a store where `init_schema` just created
        // the full table skips both (the column already exists).
        //
        // The backfill DEFAULTs are the conservative direction, not the fresh-row values:
        // - `send_count 1`, not 0 — a pre-column row's event may already have been transmitted
        //   (that build counted nothing), and 0 is the license to treat an OK:false as proof
        //   nothing is public. Assuming one prior send costs at most a slower terminalization;
        //   assuming zero re-opens the #322 burn for exactly the migrated population.
        // - `relay_url ''` is a sentinel the resolution paths translate to live config
        //   (`attempt_relay`): the pre-column build only ever sent to its configured relay.
        if !Self::column_exists(conn, "award_attempts", "send_count")? {
            conn.execute_batch(
                "ALTER TABLE award_attempts ADD COLUMN send_count INTEGER NOT NULL DEFAULT 1;",
            )?;
        }
        if !Self::column_exists(conn, "award_attempts", "relay_url")? {
            conn.execute_batch(
                "ALTER TABLE award_attempts ADD COLUMN relay_url TEXT NOT NULL DEFAULT '';",
            )?;
        }
        // v7 (#1076): NULL backfill is the honest value — a pre-v7 row was checked against the
        // default-mint wallet, and NULL rows count against the default mint.
        if !Self::column_exists(conn, "reservations", "source_mint")? {
            conn.execute_batch("ALTER TABLE reservations ADD COLUMN source_mint TEXT;")?;
        }
        // v8 columns added during the same unreleased cycle as the table. A pre-column
        // build never recorded whether it reached publication, so every row it left
        // unfinished or failed is marked possibly published (`offer_id 'unknown'`) and
        // is never silently re-run. Columns and backfill commit together or not at all.
        if !Self::column_exists(conn, "post_preparations", "offer_id")? {
            let tx = conn.unchecked_transaction()?;
            tx.execute_batch("ALTER TABLE post_preparations ADD COLUMN offer_id TEXT;")?;
            if !Self::column_exists(&tx, "post_preparations", "failed")? {
                tx.execute_batch(
                    "ALTER TABLE post_preparations ADD COLUMN failed INTEGER NOT NULL DEFAULT 0;",
                )?;
            }
            if !Self::column_exists(&tx, "post_preparations", "completed_at")? {
                tx.execute_batch("ALTER TABLE post_preparations ADD COLUMN completed_at INTEGER;")?;
            }
            tx.execute_batch(
                "UPDATE post_preparations SET offer_id = 'unknown'
                  WHERE response IS NULL OR json_extract(response, '$.error') IS NOT NULL;
                 UPDATE post_preparations SET failed = 1
                  WHERE response IS NOT NULL AND json_extract(response, '$.error') IS NOT NULL;",
            )?;
            tx.commit()?;
        }
        // v12: NULL is the honest backfill (a pre-v12 task's note, if any, is in its outcome text).
        if !Self::column_exists(conn, "swarm_tasks", "new_job_note")? {
            conn.execute_batch("ALTER TABLE swarm_tasks ADD COLUMN new_job_note TEXT;")?;
        }
        Ok(())
    }

    fn column_exists(conn: &Connection, table: &str, column: &str) -> Result<bool, StoreError> {
        let mut statement = conn.prepare(&format!("PRAGMA table_info({table})"))?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            if row.get::<_, String>(1)? == column {
                return Ok(true);
            }
        }
        Ok(false)
    }

    // ---- Session jobs (docs/specs/session-jobs.md §8.1) ----------------------------------------

    /// Open (or read) the session row, fixing its cap the first time. Returns the stored cap.
    pub fn open_session(&self, job_id: &str, cap_sats: u64, now_unix: i64) -> Result<(u64, bool), StoreError> {
        let conn = self.lock()?;
        conn.execute(
            "INSERT OR IGNORE INTO sessions (job_id, session_cap_sats, state, updated_at_unix)
             VALUES (?1, ?2, 'open', ?3)",
            params![job_id, cap_sats as i64, now_unix],
        )?;
        let (cap, state): (i64, String) = conn.query_row(
            "SELECT session_cap_sats, state FROM sessions WHERE job_id = ?1",
            [job_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok((cap as u64, state == "open"))
    }

    /// Raise (never lower below what is committed) the session cap: `reply max_session_sats`.
    pub fn set_session_cap(&self, job_id: &str, cap_sats: u64, now_unix: i64) -> Result<(), StoreError> {
        self.lock()?.execute(
            "UPDATE sessions SET session_cap_sats = ?2, updated_at_unix = ?3 WHERE job_id = ?1",
            params![job_id, cap_sats as i64, now_unix],
        )?;
        Ok(())
    }

    pub fn close_session(&self, job_id: &str, now_unix: i64) -> Result<(), StoreError> {
        self.lock()?.execute(
            "INSERT INTO sessions (job_id, session_cap_sats, state, updated_at_unix)
             VALUES (?1, 0, 'closed', ?2)
             ON CONFLICT(job_id) DO UPDATE SET state = 'closed', updated_at_unix = ?2",
            params![job_id, now_unix],
        )?;
        Ok(())
    }

    /// Persist a signed follow-up BEFORE it is reserved or published (write-once: a retry
    /// re-sends these exact bytes, §8.1). Returns the stored row for `(job, turn)` — the existing
    /// one when a live turn already holds that number.
    #[allow(clippy::too_many_arguments)]
    pub fn put_turn(
        &self,
        followup_id: &str,
        job_id: &str,
        turn: u32,
        event_json: &str,
        amount_sats: u64,
        deadline_unix: u64,
        now_unix: i64,
    ) -> Result<BuyerTurn, StoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let live: Option<String> = tx
            .query_row(
                "SELECT followup_id FROM session_turns WHERE job_id = ?1 AND turn = ?2
                 AND state NOT IN ('refused','no_response')",
                params![job_id, turn],
                |r| r.get(0),
            )
            .optional()?;
        if live.is_none() {
            tx.execute(
                "INSERT INTO session_turns (followup_id, job_id, turn, event_json, amount_sats,
                     deadline_unix, state, created_at_unix, updated_at_unix)
                 VALUES (?1,?2,?3,?4,?5,?6,'pending',?7,?7)",
                params![followup_id, job_id, turn, event_json, amount_sats as i64, deadline_unix as i64, now_unix],
            )?;
        }
        let id = live.unwrap_or_else(|| followup_id.to_owned());
        let row = read_turn(&tx, &id)?.ok_or_else(|| StoreError("turn row vanished".into()))?;
        tx.commit()?;
        Ok(row)
    }

    pub fn set_turn_state(
        &self,
        followup_id: &str,
        state: &str,
        result_id: Option<&str>,
        now_unix: i64,
    ) -> Result<(), StoreError> {
        self.lock()?.execute(
            "UPDATE session_turns SET state = ?2, result_id = COALESCE(?3, result_id),
                 updated_at_unix = ?4 WHERE followup_id = ?1",
            params![followup_id, state, result_id, now_unix],
        )?;
        Ok(())
    }

    /// Mark a `sent` turn `delivered` with its result: `false` when the turn is no longer `sent`
    /// (a settle, a refusal or a release got there first), which this never overwrites. Facts read
    /// outside the money lock record relay-seen deliveries through this, never [`Self::set_turn_state`].
    pub fn mark_turn_delivered(
        &self,
        followup_id: &str,
        result_id: &str,
        now_unix: i64,
    ) -> Result<bool, StoreError> {
        let n = self.lock()?.execute(
            "UPDATE session_turns SET state = 'delivered', result_id = ?2, updated_at_unix = ?3
             WHERE followup_id = ?1 AND state = 'sent'",
            params![followup_id, result_id, now_unix],
        )?;
        Ok(n == 1)
    }

    /// Mark a `pending` or `sent` turn `no_response` and release its reservation, in one
    /// transaction. `Ok(None)`: the turn is no longer `pending` or `sent` (a delivery seen on the
    /// relay, a settle or a refusal got there first), and nothing is written.
    /// `Ok(Some(Released::WasSpent))`: the turn was already paid for (a collect that stopped between
    /// paying and marking the turn collected), and nothing is written either: the turn stays live,
    /// so it is neither re-sent nor reported as unpaid, and its collect can still finish.
    pub fn mark_turn_no_response_and_release(
        &self,
        followup_id: &str,
        now_unix: i64,
    ) -> Result<Option<Released>, StoreError> {
        // One transaction: a failure leaves the turn `sent` with its reservation, so the next sweep
        // retries both; never a `no_response` turn still holding its sats until reconciliation.
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let n = tx.execute(
            "UPDATE session_turns SET state = 'no_response', updated_at_unix = ?2
             WHERE followup_id = ?1 AND state IN ('pending', 'sent')",
            params![followup_id, now_unix],
        )?;
        if n != 1 {
            return Ok(None);
        }
        let released = release_in(&tx, followup_id, now_unix)?;
        if released == Released::WasSpent {
            // Dropping `tx` rolls the turn's mark back.
            return Ok(Some(released));
        }
        tx.commit()?;
        Ok(Some(released))
    }

    /// One turn by its follow-up id (also how a reservation key is recognised as a turn's).
    pub fn turn(&self, followup_id: &str) -> Result<Option<BuyerTurn>, StoreError> {
        let conn = self.lock()?;
        read_turn(&conn, followup_id)
    }

    /// `(cap, state)` of a session row; `None` before the first `reply`.
    pub fn session_row(&self, job_id: &str) -> Result<Option<(u64, String)>, StoreError> {
        let conn = self.lock()?;
        Ok(conn
            .query_row(
                "SELECT session_cap_sats, state FROM sessions WHERE job_id = ?1",
                [job_id],
                |r| Ok((r.get::<_, i64>(0)? as u64, r.get(1)?)),
            )
            .optional()?)
    }

    /// The seller ended the session (`session_expired`): no further turn can start. Written even
    /// when no session row exists yet (a crash between a follow-up and `open_session`), like
    /// [`Self::close_session`], so the end is never lost.
    pub fn expire_session(&self, job_id: &str, now_unix: i64) -> Result<(), StoreError> {
        self.lock()?.execute(
            "INSERT INTO sessions (job_id, session_cap_sats, state, updated_at_unix)
             VALUES (?1, 0, 'expired', ?2)
             ON CONFLICT(job_id) DO UPDATE SET state = 'expired', updated_at_unix = ?2",
            params![job_id, now_unix],
        )?;
        Ok(())
    }

    /// Record the seller's failure of turn `key` (the job id for turn 1, else the follow-up id): its
    /// code and text in one write, so a reader never sees the code without the text read with it. A
    /// later write for the same key replaces both.
    pub fn record_seller_failure(
        &self,
        key: &str,
        job_id: &str,
        failure: &SellerFailure,
        now_unix: i64,
    ) -> Result<(), StoreError> {
        upsert_seller_failure(&*self.lock()?, key, job_id, failure, now_unix)
    }

    /// `(key, feedback_id)` of each of `job_id`'s failures whose text is not read yet (a private
    /// job's, when the relay read missed it).
    pub fn seller_failures_without_reason(
        &self,
        job_id: &str,
    ) -> Result<Vec<(String, String)>, StoreError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT key, feedback_id FROM seller_failures WHERE job_id = ?1 AND reason IS NULL",
        )?;
        let rows = stmt.query_map([job_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Fill in the text of the failure kept for `key` of `job_id`, only while it is still the one
    /// read from `feedback_id` and has none. `true` when this call filled it.
    pub fn fill_seller_failure_reason(
        &self,
        job_id: &str,
        key: &str,
        feedback_id: &str,
        reason: &str,
    ) -> Result<bool, StoreError> {
        let changed = self.lock()?.execute(
            "UPDATE seller_failures SET reason = ?3
             WHERE key = ?1 AND feedback_id = ?2 AND reason IS NULL AND job_id = ?4",
            params![key, feedback_id, reason, job_id],
        )?;
        Ok(changed == 1)
    }

    /// The jobs with a failure kept since `since_unix` whose text is not read yet, oldest failure
    /// first, at most `limit`. Each comes with a marker of its newest such failure
    /// `(created_at_unix, rowid)`: it changes when another turn of the same session fails (a new
    /// row, or a newer feedback replacing a row), so a reader can tell a new failure from an old one.
    pub fn jobs_with_failures_missing_text(
        &self,
        since_unix: i64,
        limit: usize,
    ) -> Result<Vec<(String, (i64, i64))>, StoreError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT job_id, MAX(created_at_unix), MAX(rowid) FROM seller_failures
             WHERE reason IS NULL AND created_at_unix >= ?1
             GROUP BY job_id ORDER BY MIN(created_at_unix), job_id LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![since_unix, limit as i64], |r| {
            Ok((r.get(0)?, (r.get(1)?, r.get(2)?)))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// [`Self::release`] of turn 1 together with the seller's failure that caused it, in one
    /// transaction: the failure row is written only when the reservation is freed, and no reader
    /// sees one without the other.
    pub fn release_with_seller_failure(
        &self,
        job_id: &str,
        failure: &SellerFailure,
        now_unix: i64,
    ) -> Result<Released, StoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let outcome = match read_state(&tx, job_id)? {
            None => Released::NoReservation,
            Some((ReservationState::Released, _)) => Released::AlreadyReleased,
            Some((ReservationState::Spent, _)) => Released::WasSpent,
            Some((ReservationState::Reserved, amount)) => {
                upsert_seller_failure(&tx, job_id, job_id, failure, now_unix)?;
                tx.execute(
                    "UPDATE reservations SET state = 'released', updated_at_unix = ?2
                     WHERE job_id = ?1 AND state = 'reserved'",
                    params![job_id, now_unix],
                )?;
                Released::Freed { amount }
            }
        };
        tx.commit()?;
        Ok(outcome)
    }

    /// The seller's failure of turn `key` (job id for turn 1, else follow-up id), if one came.
    pub fn seller_failure(&self, key: &str) -> Result<Option<SellerFailure>, StoreError> {
        let conn = self.lock()?;
        Ok(conn
            .query_row(
                "SELECT reason_code, reason, feedback_id FROM seller_failures WHERE key = ?1",
                [key],
                |r| {
                    Ok(SellerFailure {
                        reason_code: r.get(0)?,
                        reason: r.get(1)?,
                        feedback_id: r.get(2)?,
                    })
                },
            )
            .optional()?)
    }

    /// Every turn of a session, oldest first.
    pub fn session_turns(&self, job_id: &str) -> Result<Vec<BuyerTurn>, StoreError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {TURN_COLUMNS} FROM session_turns WHERE job_id = ?1 ORDER BY turn, created_at_unix"
        ))?;
        let rows = stmt.query_map([job_id], turn_from_row)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Spent + reserved over every turn of the session, turn 1 included (§8.1 session cap).
    pub fn session_committed_sats(&self, job_id: &str) -> Result<u64, StoreError> {
        let conn = self.lock()?;
        let total: i64 = conn.query_row(
            "SELECT COALESCE(SUM(amount_sats), 0) FROM reservations
             WHERE state IN ('reserved','spent')
               AND (job_id = ?1 OR job_id IN (SELECT followup_id FROM session_turns WHERE job_id = ?1))",
            [job_id],
            |r| r.get(0),
        )?;
        Ok(total.max(0) as u64)
    }

    /// Record (idempotently overwrite) the daemon's most recent start time.
    pub fn record_start(&self, now_unix: i64) -> Result<(), StoreError> {
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO buyer_meta (key, value) VALUES ('started_at_unix', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [now_unix.to_string()],
        )?;
        Ok(())
    }

    /// Read the current health view for `status`.
    pub fn health(&self) -> Result<HealthSnapshot, StoreError> {
        let conn = self.lock()?;
        let schema_version = read_meta_i64(&conn, "schema_version")?.unwrap_or(0);
        let started_at_unix = read_meta_i64(&conn, "started_at_unix")?.unwrap_or(0);
        let jobs = conn.query_row("SELECT COUNT(*) FROM jobs", [], |row| row.get::<_, i64>(0))?;
        Ok(HealthSnapshot {
            schema_version,
            started_at_unix,
            jobs,
        })
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, Connection>, StoreError> {
        self.conn
            .lock()
            .map_err(|_| StoreError("state DB mutex poisoned".into()))
    }

    // ---- Reservation ledger (#123) ------------------------------------------------------------
    //
    // Every mutation opens a `BEGIN IMMEDIATE` transaction so the available-check and the write are
    // ONE write-locked step. Two concurrent awards therefore serialize: the second blocks on the
    // write lock, then reads the first's committed reservation and refuses if the two together
    // would exceed available. Read-only views (`available`, `reserved_in_flight`, …) run outside a
    // transaction under the connection mutex.

    /// Reserve `amount` sats for `job_id`, refusing atomically if it would exceed
    /// `available = balance − reserved` (the wallet ceiling; see the module docs). On refusal ZERO
    /// is written. Re-reserving the same amount for a still-`Reserved` job is an idempotent no-op; a
    /// previously-`Released` row is re-reserved (subject to the check); a `Spent` row is refused.
    ///
    /// `balance` (live wallet ecash) is a snapshot the caller supplies — the store does not open the
    /// wallet. The transaction serializes only the `reserved` accumulation, which is the sole
    /// quantity concurrent awards race on. Issue #378 removed the budget ceiling, so the store no
    /// longer takes `total_cap`/`spent`.
    pub fn reserve(
        &self,
        job_id: &str,
        amount: u64,
        balance: u64,
        now_unix: i64,
    ) -> Result<Reserved, ReserveRefused> {
        self.reserve_at(job_id, amount, &MintCeiling::pooled(balance), now_unix)
    }

    /// [`reserve`](Self::reserve) against ONE funding mint's ceiling (#1076):
    /// `available = balance_at_mint − reserved against that mint`, where rows with no recorded mint
    /// count against the default. The mint is recorded on the row, so a later re-hold of the same
    /// job is checked against the same mint. [`MintCeiling::pooled`] is the pre-#1076 check (every
    /// reserved row against one balance, no mint recorded).
    pub fn reserve_at(
        &self,
        job_id: &str,
        amount: u64,
        ceiling: &MintCeiling,
        now_unix: i64,
    ) -> Result<Reserved, ReserveRefused> {
        let balance = ceiling.balance;
        let mut conn = self
            .conn
            .lock()
            .map_err(|_| ReserveRefused::Store("state DB mutex poisoned".into()))?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| ReserveRefused::Store(error.to_string()))?;

        // Existing row for this job? An idempotent re-award / a refused conflict short-circuits here
        // BEFORE the available-check so it never (double-)counts itself.
        if let Some((state, existing)) =
            read_state(&tx, job_id).map_err(|error| ReserveRefused::Store(error.to_string()))?
        {
            match state {
                ReservationState::Reserved => {
                    if existing != amount {
                        return Err(ReserveRefused::AmountMismatch {
                            job_id: job_id.to_owned(),
                            existing,
                            requested: amount,
                        });
                    }
                    // Same amount already reserved — idempotent replay, no new commitment. A live row
                    // with no recorded mint (pre-v7, or the pooled `reserve`) was counted against
                    // the default; when this re-hold is checked at the default, record it (#1076
                    // review). Only the default: that is the mint the row already counts against,
                    // so the per-mint sums do not move. Recording any other mint here would move
                    // the hold without an available-check at that mint.
                    if ceiling.is_default {
                        if let Some(mint) = ceiling.mint.as_deref() {
                            tx.execute(
                                "UPDATE reservations SET source_mint = ?2
                                 WHERE job_id = ?1 AND source_mint IS NULL",
                                params![job_id, mint],
                            )
                            .map_err(|error| ReserveRefused::Store(error.to_string()))?;
                        }
                    }
                    tx.commit()
                        .map_err(|error| ReserveRefused::Store(error.to_string()))?;
                    return Ok(Reserved::Idempotent);
                }
                ReservationState::Spent => {
                    return Err(ReserveRefused::AlreadySpent {
                        job_id: job_id.to_owned(),
                    });
                }
                // Released: fall through and re-reserve, subject to the available-check. (A released
                // row is not counted in `reserved`, so the check below correctly excludes it.)
                ReservationState::Released => {}
            }
        }

        // The available-check + the reserve write are ONE transaction. `reserved` sums only
        // `Reserved`-state rows and therefore excludes this job (fresh, or currently released).
        let reserved = sum_reserved_against(&tx, ceiling)
            .map_err(|error| ReserveRefused::Store(error.to_string()))?;
        let breakdown = available_breakdown(balance, reserved);
        if amount > breakdown.available {
            // Refuse with ZERO written — the transaction rolls back on drop, so no released→reserved
            // flip and no INSERT leak.
            return Err(ReserveRefused::InsufficientAvailable {
                requested: amount,
                available: breakdown.available,
                bound: breakdown.bound,
                mint: ceiling.mint.clone(),
            });
        }

        tx.execute(
            "INSERT INTO reservations
                 (job_id, amount_sats, state, created_at_unix, updated_at_unix, source_mint)
             VALUES (?1, ?2, 'reserved', ?3, ?3, ?4)
             ON CONFLICT(job_id) DO UPDATE SET
                 amount_sats = excluded.amount_sats,
                 state = 'reserved',
                 updated_at_unix = excluded.updated_at_unix,
                 source_mint = excluded.source_mint",
            params![job_id, amount as i64, now_unix, ceiling.mint],
        )
        .map_err(|error| ReserveRefused::Store(error.to_string()))?;
        tx.commit()
            .map_err(|error| ReserveRefused::Store(error.to_string()))?;
        Ok(Reserved::New {
            available_before: breakdown.available,
        })
    }

    /// Undo a reservation THIS award call just created, when its prepare failed before anything
    /// was signed, pinned or sent. Deletes the row (rather than marking it `released`) so the job
    /// is exactly as it was before the call: a `released` row with no pinned attempt is what a
    /// pre-attempt-ledger binary leaves behind, and `award_step` answers it with the legacy probe,
    /// whose confirmed-absent arm terminally refuses the job (2026-11-03 canary). Only a `reserved`
    /// row with no award row and no pinned attempt is deleted; anything else is left untouched and
    /// reported as not discarded.
    pub fn discard_unpinned_reservation(&self, job_id: &str) -> Result<bool, StoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let deleted = tx.execute(
            "DELETE FROM reservations WHERE job_id = ?1 AND state = 'reserved'
               AND NOT EXISTS (SELECT 1 FROM awards WHERE job_id = ?1)
               AND NOT EXISTS (SELECT 1 FROM award_attempts WHERE job_id = ?1)",
            params![job_id],
        )?;
        tx.commit()?;
        Ok(deleted == 1)
    }

    /// Release `job_id`'s reservation so its funds become available again. Idempotent: only a
    /// `Reserved` row is freed; `Released`/`Spent`/absent are no-ops (never frees twice, never frees
    /// a paid reservation).
    pub fn release(&self, job_id: &str, now_unix: i64) -> Result<Released, StoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let outcome = release_in(&tx, job_id, now_unix)?;
        tx.commit()?;
        Ok(outcome)
    }

    /// Convert `job_id`'s reservation `reserved → spent` on a successful collect. Exactly-once: only
    /// the first `Reserved → Spent` transition converts; a replayed collect sees `Spent` and does
    /// nothing (no double-label). A collect with no prior reservation inserts a `Spent` row so the
    /// job is recorded. This NEVER touches the budget ledger — that crate is the spend authority;
    /// this only moves the amount out of the `reserved` term.
    ///
    /// # Ordering obligation (the #126 wiring)
    ///
    /// This flip moves `amount` out of `reserved`. For the wallet ceiling to stay correct across the
    /// flip, the effect that takes `amount` up elsewhere MUST have already landed before this call:
    /// the wallet melt (the reduction the live `wallet_balance` reports) — else the wallet ceiling
    /// `wallet_balance − reserved` is transiently over-stated by `amount` (reserved dropped but the
    /// balance has not yet fallen).
    ///
    /// Sequenced correctly (melt, THEN convert) the amount is never in two terms at once and never in
    /// neither: the ceiling sees a single, once-only reduction with no transient over-statement and no
    /// gap. The daemon that wires collect (#126) owns this ordering. (The budget ledger's `spent`
    /// append still happens on a paid collect for audit, but #378 removed the budget ceiling, so it no
    /// longer participates in this ordering obligation.)
    pub fn convert_to_spent(
        &self,
        job_id: &str,
        amount: u64,
        now_unix: i64,
    ) -> Result<Converted, StoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let outcome = match read_state(&tx, job_id)? {
            Some((ReservationState::Spent, _)) => Converted::AlreadySpent,
            Some((ReservationState::Reserved, _)) => {
                tx.execute(
                    "UPDATE reservations SET state = 'spent', updated_at_unix = ?2
                     WHERE job_id = ?1",
                    params![job_id, now_unix],
                )?;
                Converted::FromReserved
            }
            Some((ReservationState::Released, _)) => {
                tx.execute(
                    "UPDATE reservations SET state = 'spent', updated_at_unix = ?2
                     WHERE job_id = ?1",
                    params![job_id, now_unix],
                )?;
                Converted::FromReleased
            }
            None => {
                tx.execute(
                    "INSERT INTO reservations
                         (job_id, amount_sats, state, created_at_unix, updated_at_unix)
                     VALUES (?1, ?2, 'spent', ?3, ?3)",
                    params![job_id, amount as i64, now_unix],
                )?;
                Converted::InsertedSpent
            }
        };
        tx.commit()?;
        Ok(outcome)
    }

    /// Reconcile the ledger against caller-derived per-job dispositions (relay + disk truth). For
    /// each job: `Payable` keeps the reservation, `Dead` releases it, `Paid` ensures it is `Spent`.
    /// The whole batch runs in ONE transaction (a consistent snapshot) and is idempotent — a second
    /// run with the same dispositions changes nothing. Jobs with no reservation row are skipped.
    pub fn reconcile(
        &self,
        dispositions: &Dispositions,
        now_unix: i64,
    ) -> Result<ReconcileReport, StoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut report = ReconcileReport::default();
        for (job_id, disposition) in dispositions {
            let Some((state, _amount)) = read_state(&tx, job_id)? else {
                continue; // nothing reserved for this job — nothing to reconcile.
            };
            match (disposition, state) {
                (JobDisposition::Dead, ReservationState::Reserved) => {
                    tx.execute(
                        "UPDATE reservations SET state = 'released', updated_at_unix = ?2
                         WHERE job_id = ?1 AND state = 'reserved'",
                        params![job_id, now_unix],
                    )?;
                    report.released.push(job_id.clone());
                }
                (JobDisposition::Paid, ReservationState::Reserved)
                | (JobDisposition::Paid, ReservationState::Released) => {
                    tx.execute(
                        "UPDATE reservations SET state = 'spent', updated_at_unix = ?2
                         WHERE job_id = ?1",
                        params![job_id, now_unix],
                    )?;
                    report.converted.push(job_id.clone());
                }
                // Payable, or already-terminal states for Dead/Paid: leave as-is.
                _ => report.kept.push(job_id.clone()),
            }
        }
        // Age of the oldest reservation STILL held after this pass's own writes — read inside the
        // same transaction so it can never describe a row this pass just released. `kept N` alone
        // cannot distinguish a healthy hold from a reservation nothing will ever resolve: both
        // print the identical line, forever. The age is the only term that separates them, so a
        // reader watching it climb sees the ramp while it happens rather than afterwards (#273).
        let oldest_created: Option<i64> = tx.query_row(
            "SELECT MIN(created_at_unix) FROM reservations WHERE state = 'reserved'",
            [],
            |row| row.get(0),
        )?;
        report.oldest_kept_age_secs = oldest_created.map(|created| (now_unix - created).max(0) as u64);
        tx.commit()?;
        Ok(report)
    }

    /// Sum of reservations still `Reserved` (the in-flight `reserved` term). Excludes `Spent` and
    /// `Released` rows.
    pub fn reserved_in_flight(&self) -> Result<u64, StoreError> {
        let conn = self.lock()?;
        let reserved: i64 = conn.query_row(
            "SELECT COALESCE(SUM(amount_sats), 0) FROM reservations WHERE state = 'reserved'",
            [],
            |row| row.get(0),
        )?;
        Ok(reserved.max(0) as u64)
    }

    /// `available = balance − reserved`, saturating at 0. `balance` (live wallet ecash) is a caller
    /// snapshot. See the module docs for the wallet-ceiling model.
    pub fn available(&self, balance: u64) -> Result<u64, StoreError> {
        Ok(compute_available(balance, self.reserved_in_flight()?))
    }

    /// Job ids of every still-`Reserved` row — the set the daemon must resolve to dispositions at
    /// reconcile-on-restart.
    pub fn reserved_job_ids(&self) -> Result<Vec<String>, StoreError> {
        let conn = self.lock()?;
        let mut stmt = conn
            .prepare("SELECT job_id FROM reservations WHERE state = 'reserved' ORDER BY job_id")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut ids = Vec::new();
        for row in rows {
            ids.push(row?);
        }
        Ok(ids)
    }

    /// Age in seconds, per still-`Reserved` job, measured from `created_at_unix` against the
    /// caller's `now_unix`. Clamped at 0 so a clock that moved backwards reads as "brand new"
    /// rather than as a huge age that would trip a floor.
    ///
    /// A job absent from this map has no readable row, which callers must treat as "unknown age"
    /// and never as "old enough to release".
    pub fn reserved_ages(
        &self,
        now_unix: i64,
    ) -> Result<std::collections::BTreeMap<String, u64>, StoreError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT job_id, created_at_unix FROM reservations WHERE state = 'reserved'",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        let mut ages = std::collections::BTreeMap::new();
        for row in rows {
            let (job_id, created) = row?;
            ages.insert(job_id, (now_unix - created).max(0) as u64);
        }
        Ok(ages)
    }

    /// The `(state, amount)` of a job's reservation, if any. Inspection / tests.
    pub fn reservation(&self, job_id: &str) -> Result<Option<(ReservationState, u64)>, StoreError> {
        let conn = self.lock()?;
        read_reservation(&conn, job_id)
    }

    /// Which mint a LIVE (`reserved`) reservation for `job_id` holds funds at (#1076). A released or
    /// spent row, or no row, is [`ReservationPin::Unpinned`]: the next award re-selects. Both the
    /// award re-hold and accept's funding-mint seal read this, so the mint the ledger encumbers is
    /// the mint the payment spends.
    pub fn reservation_pin(&self, job_id: &str) -> Result<ReservationPin, StoreError> {
        let conn = self.lock()?;
        query_reservation_pin(&conn, job_id, true)
    }

    /// The raw `source_mint` column for `job_id`, whatever the row's state. Inspection / tests —
    /// money decisions use [`reservation_pin`](Self::reservation_pin), which ignores dead rows.
    pub fn reservation_mint(&self, job_id: &str) -> Result<Option<String>, StoreError> {
        let conn = self.lock()?;
        let mint: Option<Option<String>> = conn
            .query_row(
                "SELECT source_mint FROM reservations WHERE job_id = ?1",
                [job_id],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?;
        Ok(mint.flatten())
    }

    // ---- Pending auto-award intents (#126/#127) ------------------------------------------------

    /// Record (or reset to `pending`) a job's auto-award intent — its `max_sats` ceiling and optional
    /// harness/model preferences. Re-posting the same job resets it to `pending` and clears any prior
    /// parked reason so the daemon re-drives it.
    pub fn put_pending_award(
        &self,
        job_id: &str,
        max_sats: u64,
        harness: Option<&str>,
        model: Option<&str>,
        now_unix: i64,
    ) -> Result<(), StoreError> {
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO pending_awards
                 (job_id, max_sats, harness, model, state, reason, created_at_unix, updated_at_unix)
             VALUES (?1, ?2, ?3, ?4, 'pending', NULL, ?5, ?5)
             ON CONFLICT(job_id) DO UPDATE SET
                 max_sats = excluded.max_sats,
                 harness = excluded.harness,
                 model = excluded.model,
                 state = 'pending',
                 reason = NULL,
                 updated_at_unix = excluded.updated_at_unix",
            params![job_id, max_sats as i64, harness, model, now_unix],
        )?;
        Ok(())
    }

    /// Every still-`pending` auto-award intent — the set the daemon re-arms on restart.
    pub fn list_pending_awards(&self) -> Result<Vec<PendingAward>, StoreError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT job_id, max_sats, harness, model FROM pending_awards
             WHERE state = 'pending' ORDER BY created_at_unix",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(PendingAward {
                job_id: row.get::<_, String>(0)?,
                max_sats: row.get::<_, i64>(1)?.max(0) as u64,
                harness: row.get::<_, Option<String>>(2)?,
                model: row.get::<_, Option<String>>(3)?,
            })
        })?;
        let mut intents = Vec::new();
        for row in rows {
            intents.push(row?);
        }
        Ok(intents)
    }

    /// Mark a job's auto-award intent `awarded` (a 3405 published, or already present on the relay).
    /// No-op if the job has no intent row.
    pub fn mark_award_awarded(&self, job_id: &str, now_unix: i64) -> Result<(), StoreError> {
        let conn = self.lock()?;
        conn.execute(
            "UPDATE pending_awards SET state = 'awarded', reason = NULL, updated_at_unix = ?2
             WHERE job_id = ?1",
            params![job_id, now_unix],
        )?;
        Ok(())
    }

    /// Mark a job's auto-award intent `parked` with a surfaced `reason` (e.g. the reservation was
    /// refused because funds shrank) — never a silent drop. No-op if the job has no intent row.
    pub fn mark_award_parked(&self, job_id: &str, reason: &str, now_unix: i64) -> Result<(), StoreError> {
        let conn = self.lock()?;
        conn.execute(
            "UPDATE pending_awards SET state = 'parked', reason = ?2, updated_at_unix = ?3
             WHERE job_id = ?1",
            params![job_id, reason, now_unix],
        )?;
        Ok(())
    }

    /// The `(state, reason)` of a job's auto-award intent, if any. Inspection / tests.
    pub fn pending_award_state(&self, job_id: &str) -> Result<Option<(String, Option<String>)>, StoreError> {
        let conn = self.lock()?;
        Ok(conn
            .query_row(
                "SELECT state, reason FROM pending_awards WHERE job_id = ?1",
                [job_id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
            )
            .optional()?)
    }

    /// Record the award the buyer PUBLISHED for `job_id`. Called from the single reserve-then-award
    /// seam ([`super::lifecycle::award_with_reservation`]) so both the manual and auto award paths
    /// are covered by construction — recording at the two call sites instead would let one drift.
    ///
    /// Idempotent by job: a re-award that republishes the same job overwrites the row rather than
    /// failing, matching the re-arm path's own idempotence. The overwrite is deliberately PARTIAL:
    /// the `agent_used`/`model_used` attribution columns are NOT in the upsert's SET list, so a
    /// repaired or re-recorded award keeps its settled attribution (#261) — see
    /// [`Self::attribute_award`] for the write-once rules that pair with this.
    pub fn record_award(
        &self,
        job_id: &str,
        claim_id: &str,
        award_event_id: &str,
        seller_pubkey: &str,
        amount_sats: u64,
        now_unix: i64,
    ) -> Result<(), StoreError> {
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO awards
                 (job_id, claim_id, award_event_id, seller_pubkey, amount_sats, awarded_at_unix)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(job_id) DO UPDATE SET
                 claim_id = excluded.claim_id,
                 award_event_id = excluded.award_event_id,
                 seller_pubkey = excluded.seller_pubkey,
                 amount_sats = excluded.amount_sats,
                 awarded_at_unix = excluded.awarded_at_unix",
            params![job_id, claim_id, award_event_id, seller_pubkey, amount_sats as i64, now_unix],
        )?;
        Ok(())
    }

    /// The published award for `job_id`, if the buyer awarded it.
    pub fn award_record(&self, job_id: &str) -> Result<Option<AwardRecord>, StoreError> {
        let conn = self.lock()?;
        Ok(conn
            .query_row(
                "SELECT job_id, claim_id, award_event_id, seller_pubkey, amount_sats,
                        awarded_at_unix, agent_used, model_used
                 FROM awards WHERE job_id = ?1",
                [job_id],
                row_to_award,
            )
            .optional()?)
    }

    /// Attribute a settled award to the worker that earned it (#261): the seller-claimed
    /// harness/model captured off the accepted result at accept time. Truth-only discipline:
    /// this is written at settlement (the first moment an earner exists) and NEVER seeded from
    /// the buyer's requested harness — an awards row with NULL attribution honestly reads
    /// "seller never reported", not a guess.
    ///
    /// Write-once is ROW-level: only a wholly-unattributed row accepts a write, so the first
    /// settled attribution wins as a UNIT and a NULL input never erases a recorded value.
    /// Per-column filling is deliberately refused — it could stitch a chimera row (agent from one
    /// result, model from another) the day the TEMPORARY single-settlement guard
    /// ([`crate::job_lifecycle`]'s `assert_single_settlement`) learns to re-bind a corrected
    /// result. Today a re-settle re-reads the immutable per-job bind, so a repeat write carries
    /// identical values and lands as the idempotent [`AttributeAward::AlreadyAttributed`].
    ///
    /// Never a silent drop: [`AttributeAward::NoAwardRow`] names the case where no awards row
    /// exists to attribute (an externally-accepted job, or an award whose `record_award` failed
    /// and was collected manually) — the caller logs it.
    pub fn attribute_award(
        &self,
        job_id: &str,
        agent_used: Option<&str>,
        model_used: Option<&str>,
    ) -> Result<AttributeAward, StoreError> {
        let conn = self.lock()?;
        let written = conn.execute(
            "UPDATE awards SET agent_used = ?2, model_used = ?3
             WHERE job_id = ?1 AND agent_used IS NULL AND model_used IS NULL",
            params![job_id, agent_used, model_used],
        )?;
        if written > 0 {
            return Ok(AttributeAward::Written);
        }
        let exists = conn
            .query_row("SELECT 1 FROM awards WHERE job_id = ?1", [job_id], |_| Ok(()))
            .optional()?
            .is_some();
        Ok(if exists {
            AttributeAward::AlreadyAttributed
        } else {
            AttributeAward::NoAwardRow
        })
    }

    /// Jobs the buyer AWARDED that have not yet settled — the delivery watcher's work set and the
    /// boot re-check's sweep set.
    ///
    /// "Not yet settled" is read from the reservation ledger rather than tracked as a new state:
    /// `reserved` is exactly "money committed, not yet paid out", because collect flips it to
    /// `spent` only after the pay lands ([`super::lifecycle::settle_after_pay`]) and a release
    /// moves it to `released`. Deriving it means there is no second lifecycle that can disagree
    /// with the ledger the budget already trusts.
    pub fn awarded_unsettled_job_ids(&self) -> Result<Vec<String>, StoreError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT a.job_id FROM awards a
             JOIN reservations r ON r.job_id = a.job_id
             WHERE r.state = 'reserved'
             ORDER BY a.awarded_at_unix",
        )?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut jobs = Vec::new();
        for row in rows {
            jobs.push(row?);
        }
        Ok(jobs)
    }

    /// Session jobs with a turn ≥ 2 the delivery watcher may have to settle — its turn work set
    /// (docs/specs/session-jobs.md §8.4). A turn's reservation is keyed by its FOLLOW-UP id, which
    /// has no `awards` row, so [`Self::awarded_unsettled_job_ids`] can never see one.
    ///
    /// A turn qualifies while it is `sent` (in flight: the watcher reads the relay to learn whether
    /// it was delivered) or `delivered`, AND its price is still held: its follow-up reservation is
    /// `reserved`, or it is a free turn (amount 0), which reserves nothing and so has no row until
    /// it settles. A settled turn (`spent`), a released one, and every `collected`, `refused` or
    /// `no_response` turn drop out. Which turn of a job settles next, and whether it may, is the
    /// caller's decision (strict turn order); this only says which jobs to look at.
    pub fn unsettled_turn_job_ids(&self) -> Result<Vec<String>, StoreError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT DISTINCT t.job_id FROM session_turns t
             LEFT JOIN reservations r ON r.job_id = t.followup_id
             WHERE t.state IN ('sent','delivered')
               AND (r.state = 'reserved' OR (r.job_id IS NULL AND t.amount_sats = 0))
             ORDER BY t.job_id",
        )?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Every job still in work as `(job_id, since)`, oldest first: it waits for an award, or its
    /// price (turn 1) or the price of one of its later turns is held, or a free later turn is open.
    /// `since` is when that open work began: the post, the reservation or the turn.
    ///
    /// A turn's reservation is keyed by its FOLLOW-UP id, so it is mapped back to the job here. A
    /// free turn has no reservation row until it settles.
    pub fn jobs_in_work(&self) -> Result<Vec<(String, i64)>, StoreError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT job_id, MIN(since) AS first FROM (
                 SELECT job_id, created_at_unix AS since FROM pending_awards WHERE state = 'pending'
                 UNION ALL
                 SELECT COALESCE(t.job_id, r.job_id), COALESCE(p.created_at_unix, r.created_at_unix)
                 FROM reservations r
                 LEFT JOIN session_turns t ON t.followup_id = r.job_id
                 LEFT JOIN pending_awards p ON p.job_id = r.job_id
                 WHERE r.state = 'reserved'
                 UNION ALL
                 SELECT t.job_id, t.created_at_unix FROM session_turns t
                 LEFT JOIN reservations r ON r.job_id = t.followup_id
                 WHERE t.state IN ('pending','sent','delivered') AND t.amount_sats = 0 AND r.job_id IS NULL
             ) GROUP BY job_id ORDER BY first, job_id",
        )?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Jobs whose award SETTLED (reservation `spent`) but whose attribution never landed — the
    /// boot heal's work set (#261). The settle-time attribution write is advisory and post-flip,
    /// so a crash after `convert_to_spent`, or a pay whose flip failed and was later converged by
    /// reconcile's `Paid` arm, strands a paid row at NULL while the durable accept-bind still
    /// holds the seller's report. Both-NULL is the same predicate the write-once guard in
    /// [`Self::attribute_award`] admits, so healing can never overwrite a recorded attribution.
    pub fn unattributed_settled_award_job_ids(&self) -> Result<Vec<String>, StoreError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT a.job_id FROM awards a
             JOIN reservations r ON r.job_id = a.job_id
             WHERE r.state = 'spent'
               AND a.agent_used IS NULL AND a.model_used IS NULL
             ORDER BY a.awarded_at_unix",
        )?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut jobs = Vec::new();
        for row in rows {
            jobs.push(row?);
        }
        Ok(jobs)
    }

    /// Every `parked` auto-award intent as `(job_id, reason)` — surfaced in `status` so a buyer sees
    /// jobs whose award could not be placed rather than silently losing them.
    pub fn parked_awards(&self) -> Result<Vec<(String, String)>, StoreError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT job_id, COALESCE(reason, '') FROM pending_awards
             WHERE state = 'parked' ORDER BY updated_at_unix",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut parked = Vec::new();
        for row in rows {
            parked.push(row?);
        }
        Ok(parked)
    }

    // ---- Award attempt outbox (#322) -----------------------------------------------------------
    //
    // Sign once, persist, re-send the same bytes. The row is written BEFORE the first send, so
    // "bytes on the wire ⇒ an attempt row exists" holds by construction, and every crash window
    // in the award path is decidable from local state alone (see
    // [`super::lifecycle::award_step`]).

    /// The award attempt pinned for `job_id`, if one was ever begun.
    pub fn award_attempt(&self, job_id: &str) -> Result<Option<AwardAttempt>, StoreError> {
        let conn = self.lock()?;
        Ok(conn
            .query_row(
                "SELECT job_id, claim_id, seller_pubkey, award_event_id, event_json, amount_sats,
                        quoted_mints_json, offer_deadline_unix, send_count, relay_url,
                        state, detail
                 FROM award_attempts WHERE job_id = ?1",
                [job_id],
                row_to_attempt,
            )
            .optional()?)
    }

    /// Pin the signed award for `job_id` — insert-once. If an attempt already exists (any state),
    /// NOTHING is written and the existing row is returned: the first signed event is the only
    /// event this job may ever publish, so a caller racing itself (or replaying after a crash)
    /// gets the pinned bytes back instead of minting new ones.
    pub fn begin_award_attempt(
        &self,
        attempt: &AwardAttempt,
        now_unix: i64,
    ) -> Result<BeginAttempt, StoreError> {
        let conn = self.lock()?;
        let inserted = conn.execute(
            "INSERT INTO award_attempts
                 (job_id, claim_id, seller_pubkey, award_event_id, event_json, amount_sats,
                  quoted_mints_json, offer_deadline_unix, send_count, relay_url, state, detail,
                  created_at_unix, updated_at_unix)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, ?9, 'pending', NULL, ?10, ?10)
             ON CONFLICT(job_id) DO NOTHING",
            params![
                attempt.job_id,
                attempt.claim_id,
                attempt.seller_pubkey,
                attempt.award_event_id,
                attempt.event_json,
                attempt.amount_sats as i64,
                attempt.quoted_mints_json,
                attempt.offer_deadline_unix,
                attempt.relay_url,
                now_unix
            ],
        )?;
        if inserted > 0 {
            return Ok(BeginAttempt::Pinned);
        }
        let existing = conn
            .query_row(
                "SELECT job_id, claim_id, seller_pubkey, award_event_id, event_json, amount_sats,
                        quoted_mints_json, offer_deadline_unix, send_count, relay_url,
                        state, detail
                 FROM award_attempts WHERE job_id = ?1",
                [&attempt.job_id],
                row_to_attempt,
            )
            .optional()?
            .ok_or_else(|| {
                StoreError(format!(
                    "award attempt insert for {} conflicted but no row reads back",
                    attempt.job_id
                ))
            })?;
        Ok(BeginAttempt::Existing(existing))
    }

    /// Record that a transmission of this attempt's event is about to START, returning the number
    /// of transmissions started BEFORE this one. Written durably ahead of the socket write, so
    /// "bytes may be on the wire" is provable from local state: a prior count of 0 licenses
    /// treating an explicit relay refusal as proof nothing is public; any higher value forbids it
    /// (an earlier send's verdict may have been lost). A crash after this write but before the
    /// send inflates the count — the conservative direction.
    pub fn record_attempt_send(&self, job_id: &str, now_unix: i64) -> Result<u64, StoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let prior: i64 = tx
            .query_row(
                "SELECT send_count FROM award_attempts WHERE job_id = ?1",
                [job_id],
                |row| row.get(0),
            )
            .optional()?
            .ok_or_else(|| {
                StoreError(format!("no award attempt for {job_id} to record a send against"))
            })?;
        tx.execute(
            "UPDATE award_attempts SET send_count = send_count + 1, updated_at_unix = ?2
             WHERE job_id = ?1",
            params![job_id, now_unix],
        )?;
        tx.commit()?;
        Ok(prior.max(0) as u64)
    }

    /// The relay acked this attempt's event (or a probe found it public). One-way: a confirmed
    /// attempt never returns to pending, and a refused one is never resurrected into confirmed —
    /// the two terminal states are reached from `pending` only.
    ///
    /// Returns whether THIS call performed the transition. `false` means the attempt was already
    /// terminal — load-bearing for callers whose follow-up writes are licensed by the transition
    /// itself (see [`Self::mark_attempt_refused`]).
    pub fn mark_attempt_confirmed(&self, job_id: &str, now_unix: i64) -> Result<bool, StoreError> {
        let conn = self.lock()?;
        let changed = conn.execute(
            "UPDATE award_attempts SET state = 'confirmed', updated_at_unix = ?2
             WHERE job_id = ?1 AND state = 'pending'",
            params![job_id, now_unix],
        )?;
        Ok(changed > 0)
    }

    /// The relay explicitly rejected this attempt's event (OK:false), or the pay window closed
    /// with the award confirmed absent. Terminal: nothing is public, and nothing may be published
    /// for this job again — recovery is a NEW offer, never a second award on this one.
    ///
    /// Returns whether THIS call performed the `pending → refused` transition. The caller may
    /// release the reservation and park the intent ONLY on `true`: a `false` means another
    /// resolver already terminalized the attempt (possibly as CONFIRMED — its award is public and
    /// its funds re-held), and acting anyway would strip funds from a recorded award (#322 review
    /// round 2).
    pub fn mark_attempt_refused(
        &self,
        job_id: &str,
        detail: &str,
        now_unix: i64,
    ) -> Result<bool, StoreError> {
        let conn = self.lock()?;
        let changed = conn.execute(
            "UPDATE award_attempts SET state = 'refused', detail = ?2, updated_at_unix = ?3
             WHERE job_id = ?1 AND state = 'pending'",
            params![job_id, detail, now_unix],
        )?;
        Ok(changed > 0)
    }

    /// Every attempt still awaiting a relay verdict — the boot sweep's work set, oldest first.
    pub fn pending_award_attempts(&self) -> Result<Vec<AwardAttempt>, StoreError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT job_id, claim_id, seller_pubkey, award_event_id, event_json, amount_sats,
                    quoted_mints_json, offer_deadline_unix, send_count, relay_url,
                    state, detail
             FROM award_attempts WHERE state = 'pending' ORDER BY created_at_unix",
        )?;
        let rows = stmt.query_map([], row_to_attempt)?;
        let mut attempts = Vec::new();
        for row in rows {
            attempts.push(row?);
        }
        Ok(attempts)
    }

    /// Refused attempts whose reservation is still `reserved` — the crash window between
    /// `mark_attempt_refused` and `release`, finished by the sweep through the chokepoint's
    /// `RefusedTerminal` arm (which releases exactly this state). Without this set the state is
    /// invisible: refused attempts appear in no other sweep, and funds would stay committed
    /// forever to a job that can never publish.
    pub fn refused_attempts_still_reserved(&self) -> Result<Vec<AwardAttempt>, StoreError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT t.job_id, t.claim_id, t.seller_pubkey, t.award_event_id, t.event_json,
                    t.amount_sats, t.quoted_mints_json, t.offer_deadline_unix, t.send_count,
                    t.relay_url, t.state, t.detail
             FROM award_attempts t
             JOIN reservations r ON r.job_id = t.job_id
             WHERE t.state = 'refused' AND r.state = 'reserved'
             ORDER BY t.created_at_unix",
        )?;
        let rows = stmt.query_map([], row_to_attempt)?;
        let mut attempts = Vec::new();
        for row in rows {
            attempts.push(row?);
        }
        Ok(attempts)
    }

    /// Job ids whose RELEASE decision the attempt machinery owns. Reconcile keeps these jobs in
    /// its pass and still acts on every other verdict — notably `Paid → spent`, the only converger
    /// for a pay whose `reserved → spent` flip failed — and only their `Dead` verdict is
    /// downgraded to `Payable` (see [`super::plan_reconcile`]). The two populations:
    ///
    /// - **pending** attempts hold their funds deliberately while the award's relay verdict is
    ///   open; releasing them only produces a release→re-reserve flip-flop with the sweep (plus a
    ///   stranding race when the freed capacity is taken in between).
    /// - **confirmed** attempts whose `awards` row is missing are the crash window between the
    ///   relay's ack and `record_award`. Their award is PROVABLY public (the row is written only
    ///   on an ack or a presence-verified repair), so reconcile classifying them `Dead` and
    ///   releasing would produce #322's exact harm ledger: award public, funds returned. The
    ///   sweep's heal re-reserves and writes the row; until it succeeds the funds stay put.
    ///
    /// A confirmed attempt that HAS its row is not listed — the normal awarded state, which
    /// reconcile has always been allowed to judge on its own evidence.
    pub fn attempt_held_job_ids(&self) -> Result<Vec<String>, StoreError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT t.job_id FROM award_attempts t
             LEFT JOIN awards a ON a.job_id = t.job_id
             WHERE t.state = 'pending'
                OR (t.state = 'confirmed' AND a.job_id IS NULL)
             ORDER BY t.job_id",
        )?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut jobs = Vec::new();
        for row in rows {
            jobs.push(row?);
        }
        Ok(jobs)
    }

    /// Confirmed attempts whose `awards` row is missing — the crash window between the relay's ack
    /// and `record_award`, healed at boot by writing the row from the attempt (which carries every
    /// field the row needs, amount included).
    pub fn confirmed_attempts_without_award_row(&self) -> Result<Vec<AwardAttempt>, StoreError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT t.job_id, t.claim_id, t.seller_pubkey, t.award_event_id, t.event_json,
                    t.amount_sats, t.quoted_mints_json, t.offer_deadline_unix, t.send_count,
                    t.relay_url, t.state, t.detail
             FROM award_attempts t
             LEFT JOIN awards a ON a.job_id = t.job_id
             WHERE t.state = 'confirmed' AND a.job_id IS NULL
             ORDER BY t.created_at_unix",
        )?;
        let rows = stmt.query_map([], row_to_attempt)?;
        let mut attempts = Vec::new();
        for row in rows {
            attempts.push(row?);
        }
        Ok(attempts)
    }
}

/// A still-pending auto-award intent: the job the daemon owes an award, its spend ceiling, and the
/// (not-yet-a-filter) harness/model preferences captured at post time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingAward {
    pub job_id: String,
    pub max_sats: u64,
    pub harness: Option<String>,
    pub model: Option<String>,
}

/// Outcome of [`BuyerStore::attribute_award`], named so the settle path can log a dropped
/// attribution instead of silently no-oping (never a silent drop).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttributeAward {
    /// The write-once guard admitted this write (the row was wholly unattributed). NOTE: an
    /// all-NULL write also returns `Written` — it records nothing and deliberately leaves the
    /// slot open to a later first real attribution — so `Written` means "the guard admitted the
    /// write", never "values landed".
    Written,
    /// The row already carries its first settled attribution — later writes never rewrite
    /// history (write-once is row-level; see [`BuyerStore::attribute_award`]).
    AlreadyAttributed,
    /// No awards row exists for this job — the attribution has nowhere to land and is dropped;
    /// the caller logs this.
    NoAwardRow,
}

/// An award the buyer PUBLISHED: the job it commits to, the claim it picked, and the 3405 that
/// carries it. Distinct from [`PendingAward`], which is the intent that preceded it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AwardRecord {
    pub job_id: String,
    pub claim_id: String,
    pub award_event_id: String,
    pub seller_pubkey: String,
    pub amount_sats: u64,
    pub awarded_at_unix: i64,
    /// Seller-claimed harness that ran the settled delivery (#261). `None` until settlement —
    /// an undelivered award has no earner — and stays `None` for sellers that report nothing.
    pub agent_used: Option<String>,
    /// Model the harness self-reported; same trust class and lifecycle as `agent_used`.
    pub model_used: Option<String>,
}

/// Map an `awards` row (in the column order [`BuyerStore::award_record`] — the mapper's only
/// caller — selects) to an [`AwardRecord`]. A new query mapping through this MUST select the
/// same 8 columns in the same order; a shorter list hits `InvalidColumnIndex` at runtime.
fn row_to_award(row: &rusqlite::Row<'_>) -> rusqlite::Result<AwardRecord> {
    Ok(AwardRecord {
        job_id: row.get::<_, String>(0)?,
        claim_id: row.get::<_, String>(1)?,
        award_event_id: row.get::<_, String>(2)?,
        seller_pubkey: row.get::<_, String>(3)?,
        amount_sats: row.get::<_, i64>(4)?.max(0) as u64,
        awarded_at_unix: row.get::<_, i64>(5)?,
        agent_used: row.get::<_, Option<String>>(6)?,
        model_used: row.get::<_, Option<String>>(7)?,
    })
}

/// One pinned award attempt (#322): the signed 3405 this job may publish — the ONLY 3405 this job
/// may ever publish — plus everything a later `awards` row or repair needs to land without
/// re-reading the relay. `event_json` is the signed event verbatim; re-sends transmit it
/// unmodified, which is what makes a retry idempotent (the event id is a content hash).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AwardAttempt {
    pub job_id: String,
    pub claim_id: String,
    pub seller_pubkey: String,
    pub award_event_id: String,
    pub event_json: String,
    pub amount_sats: u64,
    /// JSON array of the mints the claim's creq quoted at prepare time — carried so a resumed
    /// attempt reports the same `quoted_mints` a fresh publish would have.
    pub quoted_mints_json: String,
    /// The offer's deadline, captured at prepare time: past it the attempt is resolved by PROBE
    /// only (re-sending would knowingly inject a late award).
    pub offer_deadline_unix: i64,
    /// Transmissions STARTED for this event (incremented durably before each send). `0` means the
    /// bytes have provably never been handed to a socket, so an explicit relay refusal of the
    /// first transmission is proof nothing is public; any higher value means an earlier send's
    /// verdict may have been lost, and a refusal proves nothing about it.
    pub send_count: u64,
    /// The relay these bytes were pinned for (config at pin time); sends and probes target THIS,
    /// never live config.
    pub relay_url: String,
    pub state: AttemptState,
    /// Refusal detail (the relay's OK:false message, or the pay-window-expiry reason). `None`
    /// unless `state` is `Refused`.
    pub detail: Option<String>,
}

/// Lifecycle of an [`AwardAttempt`]. `Pending` is the only state with an open question; both
/// others are terminal and reached from `Pending` only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttemptState {
    /// Signed and pinned; the relay has neither acked nor refused it. The event may or may not be
    /// public — exactly the ambiguity that must never release funds or re-select a claim.
    Pending,
    /// The relay acked the event (or a probe found it) — the award is PUBLIC.
    Confirmed,
    /// The relay explicitly rejected the event, or the deadline passed with the award confirmed
    /// absent. Nothing is public; nothing may be published for this job again.
    Refused,
}

impl AttemptState {
    fn parse(raw: &str) -> Option<Self> {
        Some(match raw {
            "pending" => Self::Pending,
            "confirmed" => Self::Confirmed,
            "refused" => Self::Refused,
            _ => return None,
        })
    }
}

/// Outcome of [`BuyerStore::begin_award_attempt`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BeginAttempt {
    /// The attempt was inserted — this call's signed event is the job's pinned award.
    Pinned,
    /// An attempt already existed (any state) — NOTHING was written. The caller must drive the
    /// returned attempt (re-send ITS bytes / honor its terminal state), never its own candidate.
    Existing(AwardAttempt),
}

/// Map an `award_attempts` row (in the 12-column order every attempt query selects) to an
/// [`AwardAttempt`]. An unknown `state` label fails closed as a column-decode error rather than
/// being misread as pending.
fn row_to_attempt(row: &rusqlite::Row<'_>) -> rusqlite::Result<AwardAttempt> {
    let state_raw = row.get::<_, String>(10)?;
    let state = AttemptState::parse(&state_raw).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            10,
            rusqlite::types::Type::Text,
            format!("unknown award attempt state '{state_raw}'").into(),
        )
    })?;
    Ok(AwardAttempt {
        job_id: row.get::<_, String>(0)?,
        claim_id: row.get::<_, String>(1)?,
        seller_pubkey: row.get::<_, String>(2)?,
        award_event_id: row.get::<_, String>(3)?,
        event_json: row.get::<_, String>(4)?,
        amount_sats: row.get::<_, i64>(5)?.max(0) as u64,
        quoted_mints_json: row.get::<_, String>(6)?,
        offer_deadline_unix: row.get::<_, i64>(7)?,
        send_count: row.get::<_, i64>(8)?.max(0) as u64,
        relay_url: row.get::<_, String>(9)?,
        state,
        detail: row.get::<_, Option<String>>(11)?,
    })
}

/// Code and text of a seller's failure of turn `key`, in one row write; a later write replaces both.
fn upsert_seller_failure(
    conn: &Connection,
    key: &str,
    job_id: &str,
    failure: &SellerFailure,
    now_unix: i64,
) -> Result<(), StoreError> {
    conn.execute(
        "INSERT INTO seller_failures (key, job_id, reason_code, reason, feedback_id, created_at_unix)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(key) DO UPDATE SET reason_code = excluded.reason_code,
             reason = excluded.reason, feedback_id = excluded.feedback_id,
             created_at_unix = excluded.created_at_unix",
        params![
            key,
            job_id,
            failure.reason_code,
            failure.reason,
            failure.feedback_id,
            now_unix
        ],
    )?;
    Ok(())
}

/// [`BuyerStore::release`] inside a caller's transaction.
fn release_in(
    tx: &rusqlite::Transaction<'_>,
    job_id: &str,
    now_unix: i64,
) -> Result<Released, StoreError> {
    Ok(match read_state(tx, job_id)? {
        None => Released::NoReservation,
        Some((ReservationState::Released, _)) => Released::AlreadyReleased,
        Some((ReservationState::Spent, _)) => Released::WasSpent,
        Some((ReservationState::Reserved, amount)) => {
            tx.execute(
                "UPDATE reservations SET state = 'released', updated_at_unix = ?2
                 WHERE job_id = ?1 AND state = 'reserved'",
                params![job_id, now_unix],
            )?;
            Released::Freed { amount }
        }
    })
}

/// Read a job's `(state, amount)` from a live transaction. `None` when no row exists.
fn read_state(
    tx: &rusqlite::Transaction<'_>,
    job_id: &str,
) -> Result<Option<(ReservationState, u64)>, StoreError> {
    read_reservation(tx, job_id)
}

/// Read a job's `(state, amount)` from any [`Connection`]-like handle (a transaction derefs to
/// one). A row whose `state` is not a known label fails closed rather than being misread.
fn read_reservation(
    conn: &Connection,
    job_id: &str,
) -> Result<Option<(ReservationState, u64)>, StoreError> {
    let row: Option<(String, i64)> = conn
        .query_row(
            "SELECT state, amount_sats FROM reservations WHERE job_id = ?1",
            [job_id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
        )
        .optional()?;
    match row {
        None => Ok(None),
        Some((state, amount)) => {
            let state = ReservationState::parse(&state)
                .ok_or_else(|| StoreError(format!("unknown reservation state {state:?}")))?;
            Ok(Some((state, amount.max(0) as u64)))
        }
    }
}

/// Sum of `Reserved`-state amounts within a transaction (the in-flight `reserved` term).
fn sum_reserved(tx: &rusqlite::Transaction<'_>) -> Result<u64, StoreError> {
    let reserved: i64 = tx.query_row(
        "SELECT COALESCE(SUM(amount_sats), 0) FROM reservations WHERE state = 'reserved'",
        [],
        |row| row.get(0),
    )?;
    Ok(reserved.max(0) as u64)
}

/// The funding mint a live reservation pins (#1076). See [`BuyerStore::reservation_pin`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReservationPin {
    /// No `reserved` row: nothing is held, so the funding mint is free to be selected.
    Unpinned,
    /// A `reserved` row with no recorded mint (pre-v7, or the pooled `reserve`). It was checked
    /// against, and counts against, the configured default mint.
    Default,
    /// A `reserved` row held at this (normalized) mint.
    Mint(String),
}

fn query_reservation_pin(
    conn: &Connection,
    job_id: &str,
    has_source_mint: bool,
) -> Result<ReservationPin, StoreError> {
    let sql = if has_source_mint {
        "SELECT source_mint FROM reservations WHERE job_id = ?1 AND state = 'reserved'"
    } else {
        "SELECT NULL FROM reservations WHERE job_id = ?1 AND state = 'reserved'"
    };
    let row: Option<Option<String>> = conn
        .query_row(sql, [job_id], |row| row.get::<_, Option<String>>(0))
        .optional()?;
    Ok(match row {
        None => ReservationPin::Unpinned,
        Some(None) => ReservationPin::Default,
        Some(Some(mint)) => ReservationPin::Mint(mint),
    })
}

/// [`BuyerStore::reservation_pin`] for a caller that does not own the daemon's store — accept,
/// which also runs from the `maxplayer accept` CLI. Opens the existing DB without creating it or
/// touching its schema: no file or no `reservations` table is [`ReservationPin::Unpinned`], and a
/// table that predates `source_mint` reads live rows as [`ReservationPin::Default`] (what they
/// were checked against). Any other failure is returned — the caller must not guess a mint.
pub fn read_reservation_pin(db_path: &Path, job_id: &str) -> Result<ReservationPin, StoreError> {
    if !db_path.exists() {
        return Ok(ReservationPin::Unpinned);
    }
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    let has_table: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'reservations')",
        [],
        |row| row.get(0),
    )?;
    if !has_table {
        return Ok(ReservationPin::Unpinned);
    }
    let has_source_mint = BuyerStore::column_exists(&conn, "reservations", "source_mint")?;
    query_reservation_pin(&conn, job_id, has_source_mint)
}

/// Net balances used only for source selection. The reservation ceiling still uses raw
/// balances: reserve_at subtracts live holds atomically when it writes the new hold.
#[cfg(feature = "wallet")]
pub(crate) fn available_balances(
    db_path: &Path,
    job_id: &str,
    default_mint: &str,
    balances: &[crate::wallet_ops::MintBalance],
) -> Result<Vec<crate::wallet_ops::MintBalance>, StoreError> {
    let mut available = balances.to_vec();
    if !db_path.exists() {
        return Ok(available);
    }
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    let has_table: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'reservations')", [], |row| row.get(0))?;
    if !has_table {
        return Ok(available);
    }
    let has_source = BuyerStore::column_exists(&conn, "reservations", "source_mint")?;
    let sql = if has_source {
        "SELECT source_mint, amount_sats FROM reservations WHERE state = 'reserved' AND job_id != ?1"
    } else {
        "SELECT NULL, amount_sats FROM reservations WHERE state = 'reserved' AND job_id != ?1"
    };
    let normalize = |mint: &str| {
        crate::wallet_ops::normalize_mint_url(mint).unwrap_or_else(|_| mint.trim().to_owned())
    };
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map([job_id], |row| {
        Ok((row.get::<_, Option<String>>(0)?, row.get::<_, i64>(1)?))
    })?;
    for row in rows {
        let (mint, amount) = row?;
        let mint = normalize(mint.as_deref().unwrap_or(default_mint));
        for balance in &mut available {
            if normalize(&balance.mint_url) == mint {
                balance.balance_sats = balance.balance_sats.saturating_sub(amount.max(0) as u64);
            }
        }
    }
    Ok(available)
}

/// The in-flight `reserved` term for one ceiling (#1076). Pooled: every `Reserved` row. Per mint:
/// rows recorded at that mint, plus unrecorded (pre-v7 / pooled) rows when the mint is the default.
fn sum_reserved_against(
    tx: &rusqlite::Transaction<'_>,
    ceiling: &MintCeiling,
) -> Result<u64, StoreError> {
    let Some(mint) = ceiling.mint.as_deref() else {
        return sum_reserved(tx);
    };
    let reserved: i64 = tx.query_row(
        "SELECT COALESCE(SUM(amount_sats), 0) FROM reservations
         WHERE state = 'reserved'
           AND (source_mint = ?1 OR (source_mint IS NULL AND ?2))",
        params![mint, ceiling.is_default],
        |row| row.get(0),
    )?;
    Ok(reserved.max(0) as u64)
}

fn read_meta_i64(conn: &Connection, key: &str) -> Result<Option<i64>, StoreError> {
    let value: Option<String> = conn
        .query_row("SELECT value FROM buyer_meta WHERE key = ?1", [key], |row| {
            row.get::<_, String>(0)
        })
        .ok();
    match value {
        Some(text) => text
            .parse::<i64>()
            .map(Some)
            .map_err(|error| StoreError(format!("buyer_meta.{key} not an integer: {error}"))),
        None => Ok(None),
    }
}

#[cfg(test)]
mod tests {

    /// #1472 review (advisor-2 r3) L1: a turn-1 release and its seller failure are one write: the
    /// failure is kept only when the reservation is freed, never for a paid or released job.
    #[test]
    fn release_with_seller_failure_writes_both_or_neither() {
        let dir = tempfile::tempdir().unwrap();
        let store = BuyerStore::open(dir.path().join("buyer.sqlite")).unwrap();
        let failure = SellerFailure {
            reason_code: "delivery_failed".into(),
            reason: Some("too long".into()),
            feedback_id: "e1".into(),
        };
        assert_eq!(
            store.release_with_seller_failure("none", &failure, 1).unwrap(),
            Released::NoReservation
        );
        assert_eq!(store.seller_failure("none").unwrap(), None);
        store.reserve("j", 10, 1_000, 1).unwrap();
        assert_eq!(
            store.release_with_seller_failure("j", &failure, 2).unwrap(),
            Released::Freed { amount: 10 }
        );
        assert_eq!(store.seller_failure("j").unwrap(), Some(failure.clone()));
        let other = SellerFailure {
            feedback_id: "e2".into(),
            ..failure.clone()
        };
        assert_eq!(
            store.release_with_seller_failure("j", &other, 3).unwrap(),
            Released::AlreadyReleased
        );
        assert_eq!(store.seller_failure("j").unwrap(), Some(failure.clone()));
        store.reserve("paid", 10, 1_000, 1).unwrap();
        store.convert_to_spent("paid", 10, 2).unwrap();
        assert_eq!(
            store.release_with_seller_failure("paid", &failure, 3).unwrap(),
            Released::WasSpent
        );
        assert_eq!(store.seller_failure("paid").unwrap(), None);
    }

    /// v12: a v11 store's `swarm_tasks` gains `new_job_note` (NULL on the tasks it already had).
    #[test]
    fn a_v11_store_gains_the_new_job_note_column() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("buyer.sqlite");
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE buyer_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 INSERT INTO buyer_meta VALUES ('schema_version', '11');",
            )
            .unwrap();
            // The v11 table, as `swarm::SCHEMA` wrote it before the column.
            conn.execute_batch(&swarm::SCHEMA.replace("new_job_note      TEXT,", ""))
                .unwrap();
            assert!(!BuyerStore::column_exists(&conn, "swarm_tasks", "new_job_note").unwrap());
            conn.execute_batch(
                "INSERT INTO swarm_tasks (swarm_job_d, text, duration_secs, max_sats, state,
                     outcome, created_by, created_at_unix, updated_at_unix)
                 VALUES ('job', 'a task', 900, 100, 'queued', 'kept', 'agent', 1, 1);",
            )
            .unwrap();
        }
        let store = BuyerStore::open(&path).unwrap();
        assert_eq!(store.health().unwrap().schema_version, SCHEMA_VERSION);
        let conn = rusqlite::Connection::open(&path).unwrap();
        assert!(BuyerStore::column_exists(&conn, "swarm_tasks", "new_job_note").unwrap());
        // The task it already had reads back whole, with no note.
        let task = store.swarm_tasks("job").unwrap().pop().expect("the v11 task");
        assert_eq!(
            (task.text.as_str(), task.outcome.as_deref(), task.new_job_note),
            ("a task", Some("kept"), None)
        );
        // Opening again is a no-op.
        drop(store);
        BuyerStore::open(&path).unwrap();
    }

    /// v11: a store from an older binary gains `seller_failures` on open.
    #[test]
    fn a_v10_store_gains_seller_failures_and_keeps_the_newest_feedback() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("buyer.sqlite");
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch(
                "CREATE TABLE buyer_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 INSERT INTO buyer_meta VALUES ('schema_version', '10');",
            )
            .unwrap();
        let store = BuyerStore::open(&path).unwrap();
        assert_eq!(store.health().unwrap().schema_version, SCHEMA_VERSION);
        let failure = |code: &str, reason: Option<&str>, feedback: &str| SellerFailure {
            reason_code: code.into(),
            reason: reason.map(str::to_owned),
            feedback_id: feedback.into(),
        };
        assert_eq!(store.seller_failure("f").unwrap(), None);
        // Code and text are written together.
        let first = failure("delivery_failed", Some("too long"), "e1");
        store.record_seller_failure("f", "j", &first, 1).unwrap();
        assert_eq!(store.seller_failure("f").unwrap(), Some(first));
        // Another feedback for the same key replaces code and text, never mixing them.
        let second = failure("session_expired", None, "e2");
        store.record_seller_failure("f", "j", &second, 3).unwrap();
        assert_eq!(store.seller_failure("f").unwrap(), Some(second));
        assert_eq!(store.seller_failure("g").unwrap(), None);

        // PR #1485 r1 M1: a fill says whether it filled; the late-reason query lists each job with
        // a failure still missing text, oldest first, inside its window only.
        assert!(store.fill_seller_failure_reason("j", "f", "e2", "late text").unwrap());
        assert!(
            !store.fill_seller_failure_reason("j", "f", "e2", "again").unwrap(),
            "already filled"
        );
        assert!(
            !store.fill_seller_failure_reason("j", "g", "e9", "no such row").unwrap(),
            "nothing kept for g"
        );
        store.record_seller_failure("k2", "j2", &failure("x", None, "e3"), 20).unwrap();
        store.record_seller_failure("k1", "j1", &failure("x", None, "e4"), 10).unwrap();
        let jobs = |since, limit| -> Vec<String> {
            store
                .jobs_with_failures_missing_text(since, limit)
                .unwrap()
                .into_iter()
                .map(|(job, _)| job)
                .collect()
        };
        let marker = |job: &str| {
            store
                .jobs_with_failures_missing_text(0, 10)
                .unwrap()
                .into_iter()
                .find(|(j, _)| j == job)
                .map(|(_, m)| m)
        };
        let before = marker("j1").unwrap();
        store.record_seller_failure("k1b", "j1", &failure("x", None, "e5"), 30).unwrap();
        assert_ne!(marker("j1").unwrap(), before, "a new failure of j1 moves its marker");
        assert_eq!(
            jobs(0, 10),
            vec!["j1".to_string(), "j2".to_string()],
            "one row per job, oldest failure first; j's is filled"
        );
        assert_eq!(jobs(0, 1), vec!["j1".to_string()]);
        assert_eq!(
            jobs(15, 10),
            vec!["j2".to_string(), "j1".to_string()],
            "the window keeps j1's newer failure only"
        );
        assert!(jobs(31, 10).is_empty());
    }

    /// Session jobs §8.1 (buyer store v9): the session cap is fixed once, a live turn number is
    /// write-once (a retry gets the stored signed bytes), a refused turn frees its number, and the
    /// committed sum covers turn 1 plus every follow-up's own reservation key.
    #[test]
    fn session_turns_are_write_once_and_committed_sum_spans_turns() {
        let dir = std::env::temp_dir().join(format!("mx-buyer-sessions-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = BuyerStore::open(dir.join("buyer.sqlite")).unwrap();
        assert_eq!(store.open_session("job", 500, 1).unwrap(), (500, true));
        assert_eq!(store.open_session("job", 9, 2).unwrap(), (500, true), "cap fixed at first open");
        let a = store.put_turn("f2a", "job", 2, "{a}", 100, 50, 3).unwrap();
        let b = store.put_turn("f2b", "job", 2, "{b}", 100, 50, 4).unwrap();
        assert_eq!((b.followup_id.as_str(), b.event_json.as_str()), ("f2a", "{a}"), "write-once");
        assert_eq!(a, b);
        store.set_turn_state("f2a", "refused", None, 5).unwrap();
        let c = store.put_turn("f2c", "job", 2, "{c}", 100, 60, 6).unwrap();
        assert_eq!(c.followup_id, "f2c", "a refused turn frees its number");
        store.reserve("job", 100, 1_000, 7).unwrap();
        store.reserve("f2c", 100, 1_000, 8).unwrap();
        store.reserve("other", 100, 1_000, 8).unwrap();
        assert_eq!(store.session_committed_sats("job").unwrap(), 200);
        store.close_session("job", 9).unwrap();
        assert_eq!(store.open_session("job", 500, 10).unwrap(), (500, false));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The delivery watcher's turn work set: in-flight or delivered turns whose price is still
    /// held (priced: follow-up reservation `reserved`; free: no row yet). Settled, released and
    /// finished turns drop out, and a job is listed once however many turns qualify.
    #[test]
    fn unsettled_turn_job_ids_holds_live_turns_with_held_funds_only() {
        let dir =
            std::env::temp_dir().join(format!("mx-buyer-turn-workset-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = BuyerStore::open(dir.join("buyer.sqlite")).unwrap();
        let turn = |id: &str, job: &str, n: u32, amount: u64, state: &str| {
            store.put_turn(id, job, n, "{}", amount, 50, 1).unwrap();
            store.set_turn_state(id, state, None, 2).unwrap();
        };
        // Priced, delivered, reserved: in.
        turn("p-del", "job-a", 2, 100, "delivered");
        store.reserve("p-del", 100, 1_000, 3).unwrap();
        // Priced, sent, reserved, on the same job: the job is listed once.
        turn("p-sent", "job-a", 3, 100, "sent");
        store.reserve("p-sent", 100, 1_000, 3).unwrap();
        // Free, sent, no reservation row: in.
        turn("f-sent", "job-b", 2, 0, "sent");
        // Priced, delivered, but released: out.
        turn("p-rel", "job-c", 2, 100, "delivered");
        store.reserve("p-rel", 100, 1_000, 3).unwrap();
        store.release("p-rel", 4).unwrap();
        // Priced, delivered, already spent (settled, row not yet flipped): out.
        turn("p-spent", "job-d", 2, 100, "delivered");
        store.reserve("p-spent", 100, 1_000, 3).unwrap();
        store.convert_to_spent("p-spent", 100, 4).unwrap();
        // Priced, delivered, no reservation row at all: outside the watcher's authority.
        turn("p-none", "job-e", 2, 100, "delivered");
        // Free, already settled (a spent zero row): out.
        turn("f-spent", "job-f", 2, 0, "delivered");
        store.convert_to_spent("f-spent", 0, 4).unwrap();
        // Finished states: out, whatever the ledger says.
        turn("f-col", "job-g", 2, 0, "collected");
        turn("f-ref", "job-h", 2, 0, "refused");
        turn("f-nr", "job-i", 2, 0, "no_response");
        turn("f-pend", "job-j", 2, 0, "pending");
        assert_eq!(
            store.unsettled_turn_job_ids().unwrap(),
            vec!["job-a".to_owned(), "job-b".to_owned()]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    fn temp_db(label: &str) -> std::path::PathBuf {
        let id = NEXT.fetch_add(1, Ordering::SeqCst);
        std::env::temp_dir().join(format!("maxplayer-buyer-store-{label}-{}-{id}.sqlite", std::process::id()))
    }

    #[test]
    fn open_is_wal_and_carries_schema_and_start() {
        let path = temp_db("wal");
        let _ = std::fs::remove_file(&path);
        let store = BuyerStore::open(&path).expect("open");
        store.record_start(1234).expect("record start");

        let health = store.health().expect("health");
        assert_eq!(health.schema_version, SCHEMA_VERSION);
        assert_eq!(health.started_at_unix, 1234);
        assert_eq!(health.jobs, 0);

        // WAL mode leaves a -wal sidecar once written.
        let conn = Connection::open(&path).expect("reopen");
        let mode: String = conn
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .expect("journal_mode");
        assert_eq!(mode.to_lowercase(), "wal");

        let _ = std::fs::remove_file(&path);
    }

    // ---- Reservation ledger (#123) ------------------------------------------------------------

    use super::super::reservations::{
        Ceiling, Converted, JobDisposition, MintCeiling, Released, Reserved, ReserveRefused,
    };
    use std::collections::BTreeMap;

    fn fresh_store(label: &str) -> (BuyerStore, std::path::PathBuf) {
        let path = temp_db(label);
        let _ = std::fs::remove_file(&path);
        let store = BuyerStore::open(&path).expect("open");
        (store, path)
    }

    // A v1 database (buyer_meta + jobs only, schema_version = 1) is upgraded forward on open: the
    // reservations, pending_awards AND awards tables appear and schema_version moves to the current
    // version. No data migration, idempotent.
    #[test]
    fn open_migrates_v1_db_forward() {
        let path = temp_db("migrate");
        let _ = std::fs::remove_file(&path);
        {
            let conn = Connection::open(&path).expect("raw open");
            conn.execute_batch(
                "CREATE TABLE buyer_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 CREATE TABLE jobs (job_id TEXT PRIMARY KEY, status TEXT NOT NULL, created_at_unix INTEGER NOT NULL);
                 INSERT INTO buyer_meta (key, value) VALUES ('schema_version', '1');",
            )
            .expect("seed v1");
        }
        let store = BuyerStore::open(&path).expect("open upgrades");
        assert_eq!(store.health().expect("health").schema_version, SCHEMA_VERSION);
        // The reservations table is now usable.
        assert_eq!(store.reserved_in_flight().expect("reserved"), 0);
        store
            .reserve(&"a".repeat(64), 10, 100, 1)
            .expect("reserve on upgraded db");
        // The pending_awards table is now usable too.
        store
            .put_pending_award(&"a".repeat(64), 10, None, None, 1)
            .expect("pending award on upgraded db");
        assert_eq!(store.list_pending_awards().expect("list").len(), 1);
        // The v4 awards table is now usable too — and the job reserved above is immediately
        // enumerable as awarded-unsettled, which is the delivery watcher's entire work set.
        store
            .record_award(&"a".repeat(64), &"c".repeat(64), &"e".repeat(64), &"f".repeat(64), 10, 1)
            .expect("record award on upgraded db");
        assert_eq!(
            store.awarded_unsettled_job_ids().expect("awarded"),
            vec!["a".repeat(64)]
        );
        // Re-open is idempotent (still current version).
        let store2 = BuyerStore::open(&path).expect("reopen");
        assert_eq!(store2.health().expect("health").schema_version, SCHEMA_VERSION);
        let _ = std::fs::remove_file(&path);
    }

    // v4 → v5 (#261): a store whose `awards` table PRE-DATES the attribution columns gains them
    // on open, preserving its rows. This is the path `CREATE TABLE IF NOT EXISTS` cannot reach
    // (the table already exists) — only `migrate`'s conditional ALTERs — so it goes red if the
    // migrate step is dropped, exactly like the seller store's `requested_agent` upgrade.
    #[test]
    fn a_v4_awards_table_gains_attribution_columns_on_open() {
        let path = temp_db("migrate-v4-awards");
        let _ = std::fs::remove_file(&path);
        {
            let conn = Connection::open(&path).expect("raw open");
            conn.execute_batch(
                "CREATE TABLE buyer_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 CREATE TABLE awards (
                     job_id          TEXT PRIMARY KEY,
                     claim_id        TEXT NOT NULL,
                     award_event_id  TEXT NOT NULL,
                     seller_pubkey   TEXT NOT NULL,
                     amount_sats     INTEGER NOT NULL CHECK (amount_sats >= 0),
                     awarded_at_unix INTEGER NOT NULL
                 );
                 INSERT INTO buyer_meta (key, value) VALUES ('schema_version', '4');
                 INSERT INTO awards (job_id, claim_id, award_event_id, seller_pubkey, amount_sats, awarded_at_unix)
                 VALUES ('job-old', 'claim-old', 'award-old', 'seller-old', 3, 42);",
            )
            .expect("seed v4 shape");
        }
        let store = BuyerStore::open(&path).expect("open migrates");
        let row = store.award_record("job-old").expect("read").expect("row survived the upgrade");
        assert_eq!(row.amount_sats, 3, "pre-existing award data is untouched");
        assert_eq!(row.agent_used, None, "a pre-migration row honestly reads unreported");
        assert_eq!(row.model_used, None);
        assert_eq!(
            store
                .attribute_award("job-old", Some("grok"), None)
                .expect("attribute on upgraded db"),
            AttributeAward::Written
        );
        assert_eq!(
            store.award_record("job-old").expect("read").expect("row").agent_used.as_deref(),
            Some("grok")
        );
        assert_eq!(store.health().expect("health").schema_version, SCHEMA_VERSION);
        let _ = std::fs::remove_file(&path);
    }

    // #261 truth-only lifecycle: an award row is born with NO attribution (an undelivered award
    // has no earner — a request is not an attribution), only the settle path's `attribute_award`
    // fills it, and a settle with no awards row to land on is NAMED (NoAwardRow), never a silent
    // no-op.
    #[test]
    fn award_attribution_is_null_at_award_and_written_at_settlement() {
        let (store, path) = fresh_store("attribution-lifecycle");
        let job = "a".repeat(64);
        store
            .record_award(&job, &"c".repeat(64), &"e".repeat(64), &"f".repeat(64), 5, 100)
            .expect("award");
        let at_award = store.award_record(&job).expect("read").expect("row");
        assert_eq!(at_award.agent_used, None, "at award time nobody has earned anything yet");
        assert_eq!(at_award.model_used, None);

        assert_eq!(
            store
                .attribute_award(&job, Some("claude-agent-acp"), Some("claude-opus-5"))
                .expect("attribute"),
            AttributeAward::Written
        );
        let settled = store.award_record(&job).expect("read").expect("row");
        assert_eq!(settled.agent_used.as_deref(), Some("claude-agent-acp"));
        assert_eq!(settled.model_used.as_deref(), Some("claude-opus-5"));

        // A settle for a job with no awards row names the drop instead of swallowing it.
        assert_eq!(
            store
                .attribute_award(&"9".repeat(64), Some("grok"), None)
                .expect("no-row attribute"),
            AttributeAward::NoAwardRow
        );
        let _ = std::fs::remove_file(&path);
    }

    // #261 write-once is ROW-level: the first settled attribution wins as a UNIT — a later
    // differing write must not rewrite history OR fill columns the first settle left unreported
    // (per-column filling could stitch a chimera row across results the day single-settlement
    // learns to re-bind), and a None never erases a recorded value. A wholly-NULL first write
    // does not consume the write-once: the row stays open until a real attribution lands.
    #[test]
    fn award_attribution_is_write_once_and_null_never_erases() {
        let (store, path) = fresh_store("attribution-once");
        let job = "b".repeat(64);
        store
            .record_award(&job, &"c".repeat(64), &"e".repeat(64), &"f".repeat(64), 5, 100)
            .expect("award");

        assert_eq!(
            store.attribute_award(&job, Some("codex-acp-ng"), None).expect("first write"),
            AttributeAward::Written
        );
        assert_eq!(
            store
                .attribute_award(&job, Some("claude-agent-acp"), Some("claude-opus-5"))
                .expect("second write"),
            AttributeAward::AlreadyAttributed
        );
        let row = store.award_record(&job).expect("read").expect("row");
        assert_eq!(row.agent_used.as_deref(), Some("codex-acp-ng"), "the first attribution sticks");
        assert_eq!(
            row.model_used, None,
            "a column the first settle left unreported stays unreported — write-once is \
             row-level, never per-column stitching"
        );

        assert_eq!(
            store.attribute_award(&job, None, None).expect("null write"),
            AttributeAward::AlreadyAttributed
        );
        let after_null = store.award_record(&job).expect("read").expect("row");
        assert_eq!(after_null.agent_used.as_deref(), Some("codex-acp-ng"), "NULL never erases");
        assert_eq!(after_null.model_used, None);

        // A metadata-less first settle (both None) leaves the row wholly unattributed and OPEN:
        // it must not consume the write-once slot with nothing.
        let bare = "d".repeat(64);
        store
            .record_award(&bare, &"c".repeat(64), &"e".repeat(64), &"f".repeat(64), 5, 100)
            .expect("award");
        assert_eq!(
            store.attribute_award(&bare, None, None).expect("bare write"),
            AttributeAward::Written
        );
        assert_eq!(
            store.attribute_award(&bare, Some("grok"), None).expect("real write"),
            AttributeAward::Written,
            "an all-NULL write must not close the row to its first real attribution"
        );
        assert_eq!(
            store.award_record(&bare).expect("read").expect("row").agent_used.as_deref(),
            Some("grok")
        );
        let _ = std::fs::remove_file(&path);
    }

    // #261 boot-heal work set: exactly the SETTLED-but-unattributed awards. A reserved (not yet
    // settled) NULL row is the watcher's business, an attributed spent row is done — only
    // spent + wholly-NULL rows need healing.
    #[test]
    fn unattributed_settled_awards_selects_spent_null_rows_only() {
        let (store, path) = fresh_store("heal-work-set");
        let settled_null = "a".repeat(64);
        let settled_attributed = "b".repeat(64);
        let reserved_null = "c".repeat(64);
        for job in [&settled_null, &settled_attributed, &reserved_null] {
            store.reserve(job, 5, 100, 1).expect("reserve");
            store
                .record_award(job, &"1".repeat(64), &"2".repeat(64), &"3".repeat(64), 5, 1)
                .expect("award");
        }
        store.convert_to_spent(&settled_null, 5, 2).expect("spend");
        store.convert_to_spent(&settled_attributed, 5, 2).expect("spend");
        assert_eq!(
            store
                .attribute_award(&settled_attributed, Some("claude-agent-acp"), None)
                .expect("attribute"),
            AttributeAward::Written
        );

        assert_eq!(
            store.unattributed_settled_award_job_ids().expect("work set"),
            vec![settled_null.clone()],
            "spent + wholly-NULL only — never reserved rows, never attributed rows"
        );
        let _ = std::fs::remove_file(&path);
    }

    // The watcher's work set is DERIVED from the reservation ledger, never tracked as a second
    // state: an awarded job counts as unsettled exactly while its reservation is `reserved`, and
    // drops out the moment collect flips it to `spent` or a release moves it to `released`. Guards
    // the property that makes the watcher safe to re-run — a settled job can never be re-offered
    // to the pay path by this query.
    #[test]
    fn awarded_unsettled_follows_the_reservation_ledger() {
        let (store, path) = fresh_store("awarded-unsettled");
        let paid = "a".repeat(64);
        let dropped = "b".repeat(64);
        let waiting = "c".repeat(64);

        for (job, amount) in [(&paid, 10u64), (&dropped, 20), (&waiting, 30)] {
            store.reserve(job, amount, 1_000, 1).expect("reserve");
            store
                .record_award(job, &"c".repeat(64), &"e".repeat(64), &"f".repeat(64), amount, 1)
                .expect("record award");
        }
        // All three are awarded and still reserved ⇒ all three are the watcher's work.
        assert_eq!(
            store.awarded_unsettled_job_ids().expect("awarded").len(),
            3
        );

        store.convert_to_spent(&paid, 10, 2).expect("settle");
        store.release(&dropped, 2).expect("release");

        // Only the job still awaiting delivery remains payable-by-the-watcher.
        assert_eq!(
            store.awarded_unsettled_job_ids().expect("awarded"),
            vec![waiting.clone()]
        );

        // A reservation with no award row is NOT the watcher's business — it never awarded it.
        let foreign = "d".repeat(64);
        store.reserve(&foreign, 5, 1_000, 3).expect("reserve foreign");
        assert_eq!(
            store.awarded_unsettled_job_ids().expect("awarded"),
            vec![waiting],
            "a reserved job the buyer never awarded must not enter the watcher's work set"
        );
        let _ = std::fs::remove_file(&path);
    }

    // Pending auto-award intent lifecycle: put ⇒ listed as pending; mark_parked ⇒ off the pending
    // list, state=parked with the surfaced reason (invariant B: park, never silent drop);
    // mark_awarded ⇒ awarded; re-put ⇒ back to pending with the reason cleared.
    #[test]
    fn pending_award_lifecycle_parks_with_reason_and_rearms() {
        let (store, path) = fresh_store("pending-award");
        let job = "a".repeat(64);

        store.put_pending_award(&job, 21, Some("claude"), Some("opus"), 1).expect("put");
        let pending = store.list_pending_awards().expect("list");
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].job_id, job);
        assert_eq!(pending[0].max_sats, 21);
        assert_eq!(pending[0].harness.as_deref(), Some("claude"));

        // Park with a reason — off the pending list, visible as parked.
        store.mark_award_parked(&job, "reservation refused: funds shrank", 2).expect("park");
        assert!(store.list_pending_awards().expect("list").is_empty(), "parked is not pending");
        assert_eq!(
            store.pending_award_state(&job).expect("state"),
            Some(("parked".to_owned(), Some("reservation refused: funds shrank".to_owned())))
        );
        assert_eq!(
            store.parked_awards().expect("parked"),
            vec![(job.clone(), "reservation refused: funds shrank".to_owned())]
        );

        // Awarding clears the parked reason.
        store.mark_award_awarded(&job, 3).expect("awarded");
        assert_eq!(store.pending_award_state(&job).expect("state"), Some(("awarded".to_owned(), None)));
        assert!(store.parked_awards().expect("parked").is_empty());

        // Re-posting the same job re-arms it (back to pending, reason cleared).
        store.put_pending_award(&job, 30, None, None, 4).expect("re-put");
        assert_eq!(store.pending_award_state(&job).expect("state"), Some(("pending".to_owned(), None)));
        assert_eq!(store.list_pending_awards().expect("list")[0].max_sats, 30);
        let _ = std::fs::remove_file(&path);
    }

    // available = balance − reserved, saturating at 0 (issue #378 removed the budget ceiling; the
    // wallet is the sole ceiling).
    #[test]
    fn available_is_the_wallet_ceiling() {
        let (store, path) = fresh_store("available");
        // No reservations: available is the whole wallet balance.
        assert_eq!(store.available(100).expect("avail"), 100);
        store.reserve(&"a".repeat(64), 30, 100, 1).expect("reserve");
        assert_eq!(store.reserved_in_flight().expect("r"), 30);

        // Wallet ceiling binds: wallet balance 100 − reserved 30 = 70. `spent` is NOT part of this —
        // the live balance already netted every completed spend, so cumulative spend never drags it.
        assert_eq!(store.available(100).expect("avail"), 70);

        // Wallet ceiling saturates at 0: reserved alone exceeds a tiny live balance (never
        // underflows). balance 10 − reserved 30 → 0.
        assert_eq!(store.available(10).expect("avail"), 0);
        let _ = std::fs::remove_file(&path);
    }

    // TOOTH 1 — an award that would exceed available is REFUSED, with ZERO reserve written and
    // available unchanged. Red-on-revert: removing the `if amount > available` refuse in
    // `reserve` lets this reservation through, so the refuse assertion + the zero-write assertion
    // both fail.
    #[test]
    fn tooth1_over_available_award_refused_zero_reserve_written() {
        let (store, path) = fresh_store("tooth1");
        let job_a = "a".repeat(64);
        let job_b = "b".repeat(64);
        // balance 100, spent 0, no budget constraint. Reserve 80 → available becomes 20.
        store.reserve(&job_a, 80, 100, 1).expect("first reserve fits");
        assert_eq!(store.reserved_in_flight().expect("r"), 80);
        assert_eq!(store.available(100).expect("avail"), 20);

        // A 40-sat award would push reserved to 120 > balance 100 → refuse, bound by the wallet.
        let refused = store
            .reserve(&job_b, 40, 100, 2)
            .expect_err("over-available award must refuse");
        assert!(
            matches!(refused, ReserveRefused::InsufficientAvailable { requested: 40, available: 20, bound: Ceiling::Wallet, mint: None }),
            "unexpected refusal: {refused:?}"
        );
        // ZERO written: no row for job_b, reserved + available unchanged.
        assert!(store.reservation(&job_b).expect("read").is_none(), "refused award must write NO row");
        assert_eq!(store.reserved_in_flight().expect("r"), 80, "reserved must be unchanged");
        assert_eq!(store.available(100).expect("avail"), 20, "available must be unchanged");
        let _ = std::fs::remove_file(&path);
    }

    // TOOTH 2 — concurrent awards are serialized by BEGIN IMMEDIATE. Two independent connections
    // (two `BuyerStore` handles on the same file, so the in-process Mutex is NOT the serializer)
    // each reserve 60 against balance 100: each fits alone (avail 100) but not together (120 > 100).
    // BEGIN IMMEDIATE makes the loser block on the write lock, re-read the winner's committed 60,
    // and refuse. Exactly one succeeds; total reserved never exceeds available.
    //
    // Red-on-revert: changing `TransactionBehavior::Immediate` to `Deferred` lets both read a stale
    // reserved=0 and both commit (or the loser errors), so "exactly one clean refuse, total == 60"
    // fails.
    #[test]
    fn tooth2_concurrent_awards_serialized_exactly_one_wins() {
        use std::sync::{Arc, Barrier};

        let path = temp_db("tooth2");
        let _ = std::fs::remove_file(&path);
        // Materialize the schema once, then hand each thread its OWN connection to the same file.
        BuyerStore::open(&path).expect("create");

        let job_a = "a".repeat(64);
        let job_b = "b".repeat(64);
        let barrier = Arc::new(Barrier::new(2));

        let run = |job: String, path: std::path::PathBuf, barrier: Arc<Barrier>| {
            std::thread::spawn(move || {
                let store = BuyerStore::open(&path).expect("open");
                barrier.wait();
                store.reserve(&job, 60, 100, 1)
            })
        };
        let h_a = run(job_a.clone(), path.clone(), barrier.clone());
        let h_b = run(job_b.clone(), path.clone(), barrier.clone());
        let r_a = h_a.join().expect("join a");
        let r_b = h_b.join().expect("join b");

        let oks = [&r_a, &r_b].iter().filter(|r| r.is_ok()).count();
        let refused = [&r_a, &r_b]
            .iter()
            .filter(|r| matches!(r, Err(ReserveRefused::InsufficientAvailable { .. })))
            .count();
        assert_eq!(oks, 1, "exactly one award may win (a={r_a:?}, b={r_b:?})");
        assert_eq!(refused, 1, "the other must be a clean insufficient-available refuse (a={r_a:?}, b={r_b:?})");

        let store = BuyerStore::open(&path).expect("reopen");
        assert_eq!(
            store.reserved_in_flight().expect("r"),
            60,
            "total reserved must never exceed available — only the winner's 60 landed"
        );
        let _ = std::fs::remove_file(&path);
    }

    // TOOTH 3 — reserve→spent is exactly-once. A replayed/idempotent collect does not double-spend
    // and leaves no dangling reserve. Red-on-revert: making `convert_to_spent` leave the row
    // `reserved` (skip the transition) leaves reserved at 60, failing the "reserved == 0" assert;
    // making a replay re-convert would return FromReserved instead of AlreadySpent.
    #[test]
    fn tooth3_reserve_to_spent_is_exactly_once() {
        let (store, path) = fresh_store("tooth3");
        let job = "a".repeat(64);
        store.reserve(&job, 60, 100, 1).expect("reserve");
        assert_eq!(store.reserved_in_flight().expect("r"), 60);

        // First collect converts reserve → spent.
        assert_eq!(
            store.convert_to_spent(&job, 60, 2).expect("convert"),
            Converted::FromReserved
        );
        assert_eq!(store.reserved_in_flight().expect("r"), 0, "spent leaves the reserved term");
        assert_eq!(
            store.reservation(&job).expect("read"),
            Some((ReservationState::Spent, 60))
        );

        // Replayed collect is a no-op — never a second spend, never a dangling reserve.
        assert_eq!(
            store.convert_to_spent(&job, 60, 3).expect("replay"),
            Converted::AlreadySpent
        );
        assert_eq!(store.reserved_in_flight().expect("r"), 0);

        // Re-reserving a spent job is refused (already paid) — no phantom re-commitment.
        let refused = store.reserve(&job, 60, 100, 4).expect_err("spent job re-reserve refused");
        assert!(matches!(refused, ReserveRefused::AlreadySpent { .. }), "got {refused:?}");
        let _ = std::fs::remove_file(&path);
    }

    // TOOTH 4 (gudnuf's ANTI-LOCKUP tooth) — a reservation for a job that is no longer payable is
    // RELEASED, its funds become available again, and an award that was previously refused for
    // "insufficient funds" now SUCCEEDS. Proves funds are reclaimed, not stranded against a dead job.
    // Red-on-revert: if `release` did not free the reserved row (or counted `released` toward
    // `reserved`), the second award would still be refused, failing the "now succeeds" assert.
    #[test]
    fn tooth4_release_of_dead_job_reclaims_funds_for_a_new_award() {
        let (store, path) = fresh_store("tooth4");
        let dead = "a".repeat(64);
        let fresh = "b".repeat(64);
        // Whole balance reserved against `dead`.
        store.reserve(&dead, 100, 100, 1).expect("reserve dead");
        assert_eq!(store.available(100).expect("avail"), 0);

        // A new payable job is refused — the classic lock-up symptom.
        let refused = store
            .reserve(&fresh, 100, 100, 2)
            .expect_err("no funds while dead job holds them");
        assert!(matches!(refused, ReserveRefused::InsufficientAvailable { available: 0, .. }), "got {refused:?}");

        // The dead job is released (offer expired / declined / pay-window lapsed / …).
        assert_eq!(store.release(&dead, 3).expect("release"), Released::Freed { amount: 100 });
        assert_eq!(store.reserved_in_flight().expect("r"), 0);
        assert_eq!(store.available(100).expect("avail"), 100, "funds reclaimed, not stuck");

        // The previously-refused award now succeeds against the reclaimed funds.
        assert!(matches!(
            store.reserve(&fresh, 100, 100, 4).expect("now fits"),
            Reserved::New { .. }
        ));
        assert_eq!(store.reserved_in_flight().expect("r"), 100);

        // Release is idempotent: releasing the already-released dead job frees nothing more.
        assert_eq!(store.release(&dead, 5).expect("re-release"), Released::AlreadyReleased);
        assert_eq!(store.reserved_in_flight().expect("r"), 100, "no double-free");
        let _ = std::fs::remove_file(&path);
    }

    // TOOTH 5 — reconcile-on-restart reclaims a stale reservation. A reserved-but-now-dead job
    // survives a simulated daemon restart (re-open the durable DB); reconcile with a `Dead`
    // disposition releases it and available is restored. Idempotent: a second reconcile changes
    // nothing. Red-on-revert: if reconcile did not release `Dead` jobs, reserved would stay 100 and
    // available would not be restored.
    #[test]
    fn tooth5_reconcile_on_restart_reclaims_stale_reservation() {
        let path = temp_db("tooth5");
        let _ = std::fs::remove_file(&path);
        let dead = "a".repeat(64);
        let live = "b".repeat(64);
        {
            let store = BuyerStore::open(&path).expect("open");
            store.reserve(&dead, 60, 100, 1).expect("reserve dead");
            store.reserve(&live, 20, 100, 1).expect("reserve live");
        } // daemon "crashes" — in-memory tracking is lost, the DB persists.

        // Restart: the reservations are still on disk.
        let store = BuyerStore::open(&path).expect("restart open");
        assert_eq!(store.reserved_in_flight().expect("r"), 80);
        assert_eq!(store.reserved_job_ids().expect("ids").len(), 2);

        // The daemon resolves relay/disk truth into dispositions: `dead` is no longer payable,
        // `live` still is.
        let mut dispositions: BTreeMap<String, JobDisposition> = BTreeMap::new();
        dispositions.insert(dead.clone(), JobDisposition::Dead);
        dispositions.insert(live.clone(), JobDisposition::Payable);

        let report = store.reconcile(&dispositions, 10).expect("reconcile");
        assert_eq!(report.released, vec![dead.clone()]);
        assert_eq!(report.kept, vec![live.clone()]);
        assert_eq!(store.reserved_in_flight().expect("r"), 20, "only the live reservation remains");
        assert_eq!(store.available(100).expect("avail"), 80, "dead funds restored");

        // Idempotent — a second reconcile with the same truth changes nothing.
        let again = store.reconcile(&dispositions, 11).expect("reconcile again");
        assert!(again.released.is_empty(), "no second release");
        assert_eq!(store.reserved_in_flight().expect("r"), 20);
        let _ = std::fs::remove_file(&path);
    }

    // reconcile also converts a `Paid` job to spent — an already-paid job must not dangle as
    // `reserved` after a restart that lost the in-memory convert.
    #[test]
    fn reconcile_paid_job_converts_dangling_reserve_to_spent() {
        let (store, path) = fresh_store("reconcile-paid");
        let paid = "a".repeat(64);
        store.reserve(&paid, 40, 100, 1).expect("reserve");
        let mut dispositions: BTreeMap<String, JobDisposition> = BTreeMap::new();
        dispositions.insert(paid.clone(), JobDisposition::Paid);
        let report = store.reconcile(&dispositions, 2).expect("reconcile");
        assert_eq!(report.converted, vec![paid.clone()]);
        assert_eq!(store.reserved_in_flight().expect("r"), 0);
        assert_eq!(store.reservation(&paid).expect("read"), Some((ReservationState::Spent, 40)));
        let _ = std::fs::remove_file(&path);
    }

    // Idempotent re-award of a still-reserved job with the SAME amount is a no-op; a DIFFERENT
    // amount is refused (a job's offer amount is fixed).
    #[test]
    fn re_award_same_amount_idempotent_different_amount_refused() {
        let (store, path) = fresh_store("re-award");
        let job = "a".repeat(64);
        store.reserve(&job, 50, 100, 1).expect("reserve");
        assert_eq!(
            store.reserve(&job, 50, 100, 2).expect("idempotent"),
            Reserved::Idempotent
        );
        assert_eq!(store.reserved_in_flight().expect("r"), 50, "no double-count");
        let refused = store.reserve(&job, 70, 100, 3).expect_err("amount mismatch refused");
        assert!(matches!(refused, ReserveRefused::AmountMismatch { existing: 50, requested: 70, .. }), "got {refused:?}");
        let _ = std::fs::remove_file(&path);
    }

    // A released reservation can be re-reserved (the job came back / was re-awarded), subject to the
    // available check against the OTHER reservations.
    #[test]
    fn released_row_can_be_re_reserved() {
        let (store, path) = fresh_store("re-reserve");
        let job = "a".repeat(64);
        store.reserve(&job, 30, 100, 1).expect("reserve");
        assert_eq!(store.release(&job, 2).expect("release"), Released::Freed { amount: 30 });
        assert_eq!(store.reserved_in_flight().expect("r"), 0);
        assert!(matches!(
            store.reserve(&job, 30, 100, 3).expect("re-reserve"),
            Reserved::New { .. }
        ));
        assert_eq!(store.reserved_in_flight().expect("r"), 30);
        let _ = std::fs::remove_file(&path);
    }

    // release never frees a SPENT reservation (that would fabricate a phantom credit), and
    // releasing a job with no reservation is a clean no-op.
    #[test]
    fn release_never_frees_spent_and_noop_when_absent() {
        let (store, path) = fresh_store("release-guards");
        let job = "a".repeat(64);
        let absent = "b".repeat(64);
        store.reserve(&job, 40, 100, 1).expect("reserve");
        store.convert_to_spent(&job, 40, 2).expect("convert");
        assert_eq!(store.release(&job, 3).expect("release spent"), Released::WasSpent);
        assert_eq!(
            store.reservation(&job).expect("read"),
            Some((ReservationState::Spent, 40)),
            "a spent row must stay spent"
        );
        assert_eq!(store.release(&absent, 4).expect("release absent"), Released::NoReservation);
        let _ = std::fs::remove_file(&path);
    }

    // A collect with no prior reservation (never awarded through the ledger) records a spent row so
    // the job is not invisible; a replay is idempotent.
    #[test]
    fn convert_without_prior_reservation_inserts_spent_row() {
        let (store, path) = fresh_store("convert-noprior");
        let job = "a".repeat(64);
        assert_eq!(
            store.convert_to_spent(&job, 25, 1).expect("insert spent"),
            Converted::InsertedSpent
        );
        assert_eq!(store.reservation(&job).expect("read"), Some((ReservationState::Spent, 25)));
        assert_eq!(store.reserved_in_flight().expect("r"), 0);
        assert_eq!(
            store.convert_to_spent(&job, 25, 2).expect("replay"),
            Converted::AlreadySpent
        );
        let _ = std::fs::remove_file(&path);
    }

    // REGRESSION (gudnuf's double-count bug) — the OLD formula `available = balance − reserved −
    // spent` subtracted cumulative `spent` from the LIVE wallet balance, double-counting every
    // completed payment (the melt already reduced the balance) and progressively refusing awards the
    // buyer can actually afford. The wallet ceiling is `balance − reserved` ONLY; issue #378 removed
    // the `spent`/budget term from the reservation store entirely, so the bug cannot re-enter through
    // this API. Here the wallet holds 40 ecash after earlier completed spends (already netted by the
    // melt); a 40-sat award is affordable: wallet ceiling = 40 − 0 = 40, so it lands.
    //
    // Red-on-revert: reintroduce a `− spent` term in `compute_available` (subtracting a cumulative
    // spend the live balance already reflects) and the affordable award is wrongly refused.
    #[test]
    fn regression_completed_spend_not_double_counted_against_live_wallet() {
        let (store, path) = fresh_store("regression-double-count");
        let job = "a".repeat(64);
        // wallet_balance 40 (post-melt; earlier spends already netted), reserved 0. Award 40.
        let breakdown = store
            .reserve(&job, 40, 40, 1)
            .expect("affordable award must be allowed by the wallet ceiling");
        assert!(matches!(breakdown, Reserved::New { available_before: 40 }), "got {breakdown:?}");
        assert_eq!(store.reserved_in_flight().expect("r"), 40, "the 40-sat award landed");
        assert_eq!(store.available(40).expect("avail"), 0, "wallet ceiling now 40 − 40 = 0");
        let _ = std::fs::remove_file(&path);
    }

    // ---- Award attempt outbox (#322) -----------------------------------------------------------

    fn attempt(job: &str, claim: &str) -> AwardAttempt {
        AwardAttempt {
            job_id: job.to_owned(),
            claim_id: claim.to_owned(),
            seller_pubkey: "s".repeat(64),
            award_event_id: format!("award-for-{claim}"),
            event_json: format!("{{\"id\":\"award-for-{claim}\",\"kind\":3405}}"),
            amount_sats: 40,
            quoted_mints_json: "[\"https://testnut.example\"]".to_owned(),
            offer_deadline_unix: 9_999,
            send_count: 0,
            relay_url: "ws://relay.test".to_owned(),
            state: AttemptState::Pending,
            detail: None,
        }
    }

    // send_count is the refusal license: 0 = the bytes provably never reached a socket; each
    // recorded send bumps it BEFORE transmission and hands back the PRIOR count, so the caller
    // can tell a first transmission (refusal = proof) from a re-send (refusal = nothing).
    #[test]
    fn record_attempt_send_returns_the_prior_count_and_increments_durably() {
        let (store, path) = fresh_store("attempt-send-count");
        let job = "s".repeat(64);
        store.begin_award_attempt(&attempt(&job, "claim-s"), 1).expect("pin");

        assert_eq!(store.record_attempt_send(&job, 2).expect("first"), 0, "no prior sends");
        assert_eq!(store.record_attempt_send(&job, 3).expect("second"), 1, "one prior send");
        assert_eq!(
            store.award_attempt(&job).expect("read").expect("row").send_count,
            2,
            "both starts recorded"
        );
        assert!(
            store.record_attempt_send(&"missing".repeat(8), 4).is_err(),
            "a send against a job with no attempt is a caller bug, not a silent zero"
        );
        // The pin carried the relay these bytes belong to.
        assert_eq!(
            store.award_attempt(&job).expect("read").expect("row").relay_url,
            "ws://relay.test"
        );
        let _ = std::fs::remove_file(&path);
    }

    // The stamping SQL's other half — "a (hypothetical) higher version is left untouched (never
    // downgraded)" — is the guarantee every future rollback rests on; pin it.
    #[test]
    fn open_never_downgrades_a_higher_schema_version() {
        let path = temp_db("no-downgrade");
        let _ = std::fs::remove_file(&path);
        {
            let conn = Connection::open(&path).expect("raw open");
            conn.execute_batch(
                "CREATE TABLE buyer_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 INSERT INTO buyer_meta (key, value) VALUES ('schema_version', '99');",
            )
            .expect("seed future version");
        }
        let store = BuyerStore::open(&path).expect("an older binary still opens a newer store");
        assert_eq!(
            store.health().expect("health").schema_version,
            99,
            "opening must never stamp a LOWER version over a higher one"
        );
        let _ = std::fs::remove_file(&path);
    }

    // A v5 store (no award_attempts table) gains it on open, with pre-existing data untouched —
    // the additive-forward-only contract every prior version bump kept.
    #[test]
    fn a_v5_store_gains_the_attempt_table_on_open() {
        let path = temp_db("migrate-v5-attempts");
        let _ = std::fs::remove_file(&path);
        {
            let conn = Connection::open(&path).expect("raw open");
            conn.execute_batch(
                "CREATE TABLE buyer_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 CREATE TABLE awards (
                     job_id          TEXT PRIMARY KEY,
                     claim_id        TEXT NOT NULL,
                     award_event_id  TEXT NOT NULL,
                     seller_pubkey   TEXT NOT NULL,
                     amount_sats     INTEGER NOT NULL CHECK (amount_sats >= 0),
                     awarded_at_unix INTEGER NOT NULL,
                     agent_used      TEXT,
                     model_used      TEXT
                 );
                 INSERT INTO buyer_meta (key, value) VALUES ('schema_version', '5');
                 INSERT INTO awards (job_id, claim_id, award_event_id, seller_pubkey, amount_sats, awarded_at_unix)
                 VALUES ('job-old', 'claim-old', 'award-old', 'seller-old', 3, 42);",
            )
            .expect("seed v5 shape");
        }
        let store = BuyerStore::open(&path).expect("open migrates");
        assert_eq!(store.health().expect("health").schema_version, SCHEMA_VERSION);
        assert_eq!(
            store.award_record("job-old").expect("read").expect("row survived").amount_sats,
            3,
            "pre-existing award data is untouched"
        );
        // The attempt table is usable, and a v5-era job honestly has no attempt.
        assert!(store.award_attempt("job-old").expect("read").is_none());
        assert!(matches!(
            store.begin_award_attempt(&attempt("job-new", "claim-new"), 7).expect("pin"),
            BeginAttempt::Pinned
        ));
        let _ = std::fs::remove_file(&path);
    }

    // The PK is the invariant: a second begin — even one carrying a DIFFERENT claim and different
    // bytes — writes nothing and hands back the pinned attempt. This is the line that makes claim
    // re-selection structurally impossible (#322).
    #[test]
    fn begin_award_attempt_pins_once_and_a_rival_candidate_gets_the_original_back() {
        let (store, path) = fresh_store("attempt-pin");
        let job = "j".repeat(64);
        assert!(matches!(
            store.begin_award_attempt(&attempt(&job, "claim-first"), 1).expect("pin"),
            BeginAttempt::Pinned
        ));

        let rival = attempt(&job, "claim-second");
        match store.begin_award_attempt(&rival, 2).expect("second begin") {
            BeginAttempt::Existing(existing) => {
                assert_eq!(existing.claim_id, "claim-first", "the FIRST claim stays pinned");
                assert_eq!(existing.award_event_id, "award-for-claim-first");
                assert_eq!(existing.state, AttemptState::Pending);
            }
            BeginAttempt::Pinned => panic!("a second attempt for one job must never pin"),
        }
        let row = store.award_attempt(&job).expect("read").expect("row");
        assert_eq!(row.claim_id, "claim-first", "the rival wrote nothing");
        assert_eq!(row.event_json, attempt(&job, "claim-first").event_json, "bytes unchanged");
        let _ = std::fs::remove_file(&path);
    }

    // State transitions are one-way and reached from `pending` only: a refusal can never overwrite
    // a confirmation (and vice versa), so a late relay verdict cannot rewrite settled history.
    // The RETURN VALUE is the license callers act on (#322 round 2): `true` = this call performed
    // the transition (a release it implies is yours to do); `false` = someone else already
    // terminalized it (write nothing).
    #[test]
    fn attempt_states_move_one_way_from_pending_only() {
        let (store, path) = fresh_store("attempt-states");
        let confirmed_job = "c".repeat(64);
        let refused_job = "r".repeat(64);

        store.begin_award_attempt(&attempt(&confirmed_job, "claim-c"), 1).expect("pin");
        assert!(
            store.mark_attempt_confirmed(&confirmed_job, 2).expect("confirm"),
            "the transition is this call's"
        );
        assert_eq!(
            store.award_attempt(&confirmed_job).expect("read").expect("row").state,
            AttemptState::Confirmed
        );
        assert!(
            !store.mark_attempt_confirmed(&confirmed_job, 2).expect("confirm replay"),
            "a replay reports it did nothing"
        );
        // A late refusal against a confirmed attempt is a no-op that SAYS SO, detail stays empty.
        assert!(
            !store.mark_attempt_refused(&confirmed_job, "late verdict", 3).expect("refuse no-op"),
            "losing the race must return false — the caller's release is licensed by true"
        );
        let row = store.award_attempt(&confirmed_job).expect("read").expect("row");
        assert_eq!(row.state, AttemptState::Confirmed, "confirmed is terminal");
        assert_eq!(row.detail, None);

        store.begin_award_attempt(&attempt(&refused_job, "claim-r"), 1).expect("pin");
        assert!(store.mark_attempt_refused(&refused_job, "blocked: policy", 2).expect("refuse"));
        let row = store.award_attempt(&refused_job).expect("read").expect("row");
        assert_eq!(row.state, AttemptState::Refused);
        assert_eq!(row.detail.as_deref(), Some("blocked: policy"), "the refusal names its reason");
        // A late confirmation against a refused attempt is a no-op.
        assert!(!store.mark_attempt_confirmed(&refused_job, 3).expect("confirm no-op"));
        assert_eq!(
            store.award_attempt(&refused_job).expect("read").expect("row").state,
            AttemptState::Refused,
            "refused is terminal"
        );
        let _ = std::fs::remove_file(&path);
    }

    // The two round-2 work sets: crashed refusals (refused + still reserved) get finished by the
    // sweep; pending-attempt jobs are the set reconcile must leave alone.
    #[test]
    fn refused_reserved_and_pending_attempt_work_sets_select_correctly() {
        let (store, path) = fresh_store("r2-work-sets");
        let crashed = "a".repeat(64);
        let finished = "b".repeat(64);
        let pending = "p".repeat(64);

        // Crashed refusal: refused attempt, reservation still held.
        store.reserve(&crashed, 40, 200, 1).expect("reserve");
        store.begin_award_attempt(&attempt(&crashed, "claim-a"), 1).expect("pin");
        assert!(store.mark_attempt_refused(&crashed, "blocked", 2).expect("refuse"));

        // Finished refusal: refused attempt, funds released — nothing left to do.
        store.reserve(&finished, 40, 200, 3).expect("reserve");
        store.begin_award_attempt(&attempt(&finished, "claim-b"), 3).expect("pin");
        assert!(store.mark_attempt_refused(&finished, "blocked", 4).expect("refuse"));
        store.release(&finished, 5).expect("release");

        // Pending attempt: reconcile must skip it.
        store.reserve(&pending, 40, 200, 6).expect("reserve");
        store.begin_award_attempt(&attempt(&pending, "claim-p"), 6).expect("pin");

        // Refused attempt on an already-PAID job: correctly in neither set — there is nothing
        // to release and nothing open.
        let paid = "q".repeat(64);
        store.reserve(&paid, 40, 200, 7).expect("reserve");
        store.begin_award_attempt(&attempt(&paid, "claim-q"), 7).expect("pin");
        assert!(store.mark_attempt_refused(&paid, "blocked", 8).expect("refuse"));
        store.convert_to_spent(&paid, 40, 9).expect("spent");

        let crashed_set: Vec<String> = store
            .refused_attempts_still_reserved()
            .expect("set")
            .into_iter()
            .map(|a| a.job_id)
            .collect();
        assert_eq!(crashed_set, vec![crashed], "only the refused+reserved crash state");

        // The shield covers open-verdict PENDING rows and CONFIRMED rows whose awards row is
        // missing (their award is provably public — releasing would be #322's harm ledger). A
        // confirmed row WITH its awards row is not shielded: that is the normal awarded state.
        let confirmed_no_row = "z".repeat(64);
        store.reserve(&confirmed_no_row, 40, 400, 10).expect("reserve");
        store.begin_award_attempt(&attempt(&confirmed_no_row, "claim-z"), 10).expect("pin");
        assert!(store.mark_attempt_confirmed(&confirmed_no_row, 11).expect("confirm"));
        let confirmed_with_row = "y".repeat(64);
        store.reserve(&confirmed_with_row, 40, 400, 12).expect("reserve");
        store.begin_award_attempt(&attempt(&confirmed_with_row, "claim-y"), 12).expect("pin");
        assert!(store.mark_attempt_confirmed(&confirmed_with_row, 13).expect("confirm"));
        store
            .record_award(&confirmed_with_row, "claim-y", "award-y", &"s".repeat(64), 40, 14)
            .expect("record");

        let mut held = store.attempt_held_job_ids().expect("held set");
        held.sort();
        let mut want = vec![pending.clone(), confirmed_no_row.clone()];
        want.sort();
        assert_eq!(
            held, want,
            "the release shield must cover open verdicts AND public-but-unrecorded awards, \
             nothing else"
        );
        let _ = std::fs::remove_file(&path);
    }

    // ---- #1076: per-mint reservation ceilings ------------------------------------------------

    const MINT_DEFAULT: &str = "https://default.example";
    const MINT_EXTRA: &str = "https://extra.example";

    // The #1076 repro at the store: 0 at the default, 300 at an extra mint, a 200 reservation
    // checked against the extra mint's ceiling FITS and records that mint. Red-on-revert: checking
    // against the default-mint balance (0) refuses exactly as the issue reports.
    #[test]
    fn a_covering_extra_mint_balance_reserves_and_records_the_mint() {
        let (store, path) = fresh_store("mint-extra-covers");
        let job = "a".repeat(64);
        let refused = store
            .reserve_at(&job, 200, &MintCeiling::at_mint(MINT_DEFAULT, 0, true), 1)
            .expect_err("the default mint holds nothing");
        assert!(refused.to_string().contains(MINT_DEFAULT), "names the mint: {refused}");
        store
            .reserve_at(&job, 200, &MintCeiling::at_mint(MINT_EXTRA, 300, false), 2)
            .expect("the extra mint covers it");
        assert_eq!(store.reservation_mint(&job).expect("mint").as_deref(), Some(MINT_EXTRA));
        let _ = std::fs::remove_file(&path);
    }

    // Reservations only count against the mint they were checked at: a reservation at the extra
    // mint does not shrink the default's ceiling, and vice versa — but two at the SAME mint do.
    #[test]
    fn reservations_count_only_against_their_own_mint() {
        let (store, path) = fresh_store("mint-separate");
        let extra = MintCeiling::at_mint(MINT_EXTRA, 300, false);
        let default = MintCeiling::at_mint(MINT_DEFAULT, 100, true);
        store.reserve_at(&"a".repeat(64), 200, &extra, 1).expect("extra 200 of 300");
        store.reserve_at(&"b".repeat(64), 100, &default, 2).expect("default untouched by extra");
        let refused = store
            .reserve_at(&"c".repeat(64), 150, &extra, 3)
            .expect_err("extra has 100 left");
        assert!(
            matches!(refused, ReserveRefused::InsufficientAvailable { requested: 150, available: 100, .. }),
            "got {refused:?}"
        );
        let _ = std::fs::remove_file(&path);
    }

    // A row with no recorded mint (every pre-v7 row, and the pooled fallback) was checked against
    // the default-mint wallet, so it counts against the default — and ONLY the default.
    #[test]
    fn unrecorded_rows_count_against_the_default_mint_only() {
        let (store, path) = fresh_store("mint-legacy");
        store.reserve(&"a".repeat(64), 80, 100, 1).expect("legacy pooled reserve");
        assert_eq!(store.reservation_mint(&"a".repeat(64)).expect("mint"), None);
        let refused = store
            .reserve_at(&"b".repeat(64), 40, &MintCeiling::at_mint(MINT_DEFAULT, 100, true), 2)
            .expect_err("the legacy 80 counts against the default");
        assert!(matches!(refused, ReserveRefused::InsufficientAvailable { available: 20, .. }));
        store
            .reserve_at(&"c".repeat(64), 40, &MintCeiling::at_mint(MINT_EXTRA, 40, false), 3)
            .expect("the legacy row does not count against another mint");
        let _ = std::fs::remove_file(&path);
    }

    // A v6 store (reservations without `source_mint`) gains the column on open; its rows read as
    // unrecorded and keep counting against the default.
    #[test]
    fn a_v6_reservations_table_gains_source_mint_on_open() {
        let path = temp_db("migrate-v7-source-mint");
        let _ = std::fs::remove_file(&path);
        {
            let conn = Connection::open(&path).expect("raw open");
            conn.execute_batch(
                "CREATE TABLE buyer_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 CREATE TABLE reservations (
                     job_id          TEXT PRIMARY KEY,
                     amount_sats     INTEGER NOT NULL CHECK (amount_sats >= 0),
                     state           TEXT NOT NULL CHECK (state IN ('reserved','spent','released')),
                     created_at_unix INTEGER NOT NULL,
                     updated_at_unix INTEGER NOT NULL
                 );
                 INSERT INTO buyer_meta (key, value) VALUES ('schema_version', '6');
                 INSERT INTO reservations VALUES ('job-old', 70, 'reserved', 1, 1);",
            )
            .expect("seed v6 shape");
        }
        let store = BuyerStore::open(&path).expect("open migrates the column in");
        assert_eq!(store.health().expect("health").schema_version, SCHEMA_VERSION);
        assert_eq!(store.reservation_mint("job-old").expect("mint"), None);
        let refused = store
            .reserve_at(&"n".repeat(64), 40, &MintCeiling::at_mint(MINT_DEFAULT, 100, true), 2)
            .expect_err("the migrated 70 still counts against the default");
        assert!(matches!(refused, ReserveRefused::InsufficientAvailable { available: 30, .. }));
        let _ = std::fs::remove_file(&path);
    }

    // #1076 review: only a LIVE reservation pins a mint. A released row keeps its column (history)
    // but no longer pins, so the next award re-selects; re-reserving records the new mint.
    #[test]
    fn reservation_pin_ignores_released_rows() {
        let (store, path) = fresh_store("pin-released");
        let job = "a".repeat(64);
        store
            .reserve_at(&job, 200, &MintCeiling::at_mint(MINT_EXTRA, 300, false), 1)
            .expect("reserve");
        assert_eq!(store.reservation_pin(&job).expect("pin"), ReservationPin::Mint(MINT_EXTRA.into()));
        store.release(&job, 2).expect("release");
        assert_eq!(store.reservation_pin(&job).expect("pin"), ReservationPin::Unpinned);
        assert_eq!(store.reservation_mint(&job).expect("raw").as_deref(), Some(MINT_EXTRA));
        store
            .reserve_at(&job, 200, &MintCeiling::at_mint(MINT_DEFAULT, 500, true), 3)
            .expect("re-reserve at the default");
        assert_eq!(store.reservation_pin(&job).expect("pin"), ReservationPin::Mint(MINT_DEFAULT.into()));
        let _ = std::fs::remove_file(&path);
    }

    // #1076 review: a live unrecorded row gains the default mint on an idempotent re-hold checked
    // at the default — and ONLY the default, the mint it already counts against.
    #[test]
    fn an_idempotent_rehold_records_the_default_on_an_unrecorded_row() {
        let (store, path) = fresh_store("pin-backfill");
        let job = "a".repeat(64);
        store.reserve(&job, 200, 500, 1).expect("pooled reserve");
        assert_eq!(store.reservation_pin(&job).expect("pin"), ReservationPin::Default);
        let replay = store
            .reserve_at(&job, 200, &MintCeiling::at_mint(MINT_EXTRA, 900, false), 2)
            .expect("idempotent");
        assert_eq!(replay, Reserved::Idempotent);
        assert_eq!(
            store.reservation_pin(&job).expect("pin"),
            ReservationPin::Default,
            "a non-default re-hold must not move the hold without a check at that mint"
        );
        let replay = store
            .reserve_at(&job, 200, &MintCeiling::at_mint(MINT_DEFAULT, 500, true), 3)
            .expect("idempotent");
        assert_eq!(replay, Reserved::Idempotent);
        assert_eq!(store.reservation_pin(&job).expect("pin"), ReservationPin::Mint(MINT_DEFAULT.into()));
        assert_eq!(store.reserved_in_flight().expect("r"), 200, "the backfill moved no money");
        let _ = std::fs::remove_file(&path);
    }

    // The accept-side reader tolerates older ledgers: a v6 table (no `source_mint`) reads a live row
    // as Default; a DB without a reservations table reads Unpinned. It never creates or migrates.
    #[test]
    fn read_reservation_pin_handles_older_ledgers_without_migrating() {
        let path = temp_db("pin-reader-v6");
        let _ = std::fs::remove_file(&path);
        {
            let conn = Connection::open(&path).expect("raw open");
            conn.execute_batch(
                "CREATE TABLE reservations (
                     job_id TEXT PRIMARY KEY, amount_sats INTEGER NOT NULL, state TEXT NOT NULL,
                     created_at_unix INTEGER NOT NULL, updated_at_unix INTEGER NOT NULL
                 );
                 INSERT INTO reservations VALUES ('live', 70, 'reserved', 1, 1);
                 INSERT INTO reservations VALUES ('dead', 70, 'released', 1, 1);",
            )
            .expect("seed v6");
        }
        assert_eq!(read_reservation_pin(&path, "live").expect("live"), ReservationPin::Default);
        assert_eq!(read_reservation_pin(&path, "dead").expect("dead"), ReservationPin::Unpinned);
        let conn = Connection::open(&path).expect("reopen");
        assert!(
            !BuyerStore::column_exists(&conn, "reservations", "source_mint").expect("cols"),
            "the reader must not migrate the daemon's DB"
        );
        drop(conn);
        let _ = std::fs::remove_file(&path);

        let empty = temp_db("pin-reader-empty");
        let _ = std::fs::remove_file(&empty);
        Connection::open(&empty).expect("create").execute_batch("CREATE TABLE t (x);").expect("t");
        assert_eq!(read_reservation_pin(&empty, "x").expect("no table"), ReservationPin::Unpinned);
        let _ = std::fs::remove_file(&empty);
    }

    // The v6 in-cycle column migration's backfill DEFAULTS are the conservative direction, and
    // that sentence has to have a tooth (#322 round 3): a pre-column row gets `send_count = 1` —
    // its event may already have been transmitted, and 0 is the license to treat an OK:false as
    // proof nothing is public — and the `''` relay sentinel the resolution paths translate to
    // live config. Red-on-revert: flip the ALTER's DEFAULT back to 0 and this fails.
    #[test]
    fn a_pre_column_attempt_row_backfills_conservative_defaults_on_open() {
        let path = temp_db("migrate-v6-columns");
        let _ = std::fs::remove_file(&path);
        {
            let conn = Connection::open(&path).expect("raw open");
            conn.execute_batch(
                "CREATE TABLE buyer_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 CREATE TABLE award_attempts (
                     job_id              TEXT PRIMARY KEY,
                     claim_id            TEXT NOT NULL,
                     seller_pubkey       TEXT NOT NULL,
                     award_event_id      TEXT NOT NULL,
                     event_json          TEXT NOT NULL,
                     amount_sats         INTEGER NOT NULL CHECK (amount_sats >= 0),
                     quoted_mints_json   TEXT NOT NULL DEFAULT '[]',
                     offer_deadline_unix INTEGER NOT NULL,
                     state               TEXT NOT NULL CHECK (state IN ('pending','confirmed','refused')),
                     detail              TEXT,
                     created_at_unix     INTEGER NOT NULL,
                     updated_at_unix     INTEGER NOT NULL
                 );
                 INSERT INTO buyer_meta (key, value) VALUES ('schema_version', '6');
                 INSERT INTO award_attempts (job_id, claim_id, seller_pubkey, award_event_id,
                                             event_json, amount_sats, quoted_mints_json,
                                             offer_deadline_unix, state, detail,
                                             created_at_unix, updated_at_unix)
                 VALUES ('job-old', 'claim-old', 'seller-old', 'award-old', '{}', 3, '[]',
                         9999, 'pending', NULL, 1, 1);",
            )
            .expect("seed pre-column v6 shape");
        }
        let store = BuyerStore::open(&path).expect("open migrates the columns in");
        let row = store.award_attempt("job-old").expect("read").expect("row survived");
        assert_eq!(
            row.send_count, 1,
            "a pre-column row may already have transmitted — backfill must assume ONE prior \
             send, never zero (zero licenses a terminal refusal)"
        );
        assert_eq!(row.relay_url, "", "the relay sentinel resolves to live config at use sites");
        // And a FRESH pin in the same store still starts at zero — the backfill is for existing
        // rows only.
        store.begin_award_attempt(&attempt(&"n".repeat(64), "claim-n"), 2).expect("pin");
        assert_eq!(
            store.award_attempt(&"n".repeat(64)).expect("read").expect("row").send_count,
            0,
            "fresh rows keep the genuine never-transmitted license"
        );
        let _ = std::fs::remove_file(&path);
    }

    // The two sweep queries select exactly their work sets: pending → the resend sweep;
    // confirmed-without-awards-row → the crash-window heal. Terminal/covered rows appear in neither.
    #[test]
    fn attempt_sweep_queries_select_their_work_sets_only() {
        let (store, path) = fresh_store("attempt-sweeps");
        let pending_job = "p".repeat(64);
        let healed_job = "h".repeat(64);
        let covered_job = "d".repeat(64);
        let refused_job = "x".repeat(64);

        store.begin_award_attempt(&attempt(&pending_job, "claim-p"), 1).expect("pin");

        store.begin_award_attempt(&attempt(&healed_job, "claim-h"), 2).expect("pin");
        store.mark_attempt_confirmed(&healed_job, 3).expect("confirm");

        store.begin_award_attempt(&attempt(&covered_job, "claim-d"), 4).expect("pin");
        store.mark_attempt_confirmed(&covered_job, 5).expect("confirm");
        store
            .record_award(&covered_job, "claim-d", "award-for-claim-d", &"s".repeat(64), 40, 6)
            .expect("record");

        store.begin_award_attempt(&attempt(&refused_job, "claim-x"), 7).expect("pin");
        store.mark_attempt_refused(&refused_job, "blocked", 8).expect("refuse");

        let pending: Vec<String> =
            store.pending_award_attempts().expect("pending").into_iter().map(|a| a.job_id).collect();
        assert_eq!(pending, vec![pending_job.clone()], "only the unresolved attempt needs a resend");

        let heal: Vec<String> = store
            .confirmed_attempts_without_award_row()
            .expect("heal set")
            .into_iter()
            .map(|a| a.job_id)
            .collect();
        assert_eq!(heal, vec![healed_job], "only confirmed-without-row needs the heal");
        let _ = std::fs::remove_file(&path);
    }
}
