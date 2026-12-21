//! Private Buzz turn ledger. Callers supply canonical event IDs and a conversation
//! scope including principals. Keep all communities in the same database.
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

pub(super) fn init(db: &Connection) -> rusqlite::Result<()> {
    // The original event ID doubles as the permanent, scope-independent replay key.
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS buzz_connector_turns (
            event_id TEXT PRIMARY KEY NOT NULL,
            scope TEXT NOT NULL,
            turn INTEGER NOT NULL CHECK (turn > 0),
            state TEXT NOT NULL CHECK (state IN ('reserved','sent_unknown','delivered')),
            reply_id TEXT UNIQUE,
            delivered_at INTEGER,
            CHECK ((state = 'delivered') = (delivered_at IS NOT NULL)),
            CHECK ((state = 'reserved') = (reply_id IS NULL)),
            UNIQUE (scope, turn)
        );
        CREATE VIEW IF NOT EXISTS connector_history AS
        SELECT 'buzz' AS source, json_extract(scope,'$[2]') AS job,
               json_extract(scope,'$[3]') AS buyer, json_extract(scope,'$[4]') AS seller,
               turn, event_id, reply_id,
               CASE state WHEN 'delivered' THEN 'seller-reported' ELSE 'held' END AS delivery
        FROM buzz_connector_turns;",
    )
}

#[cfg(test)]
pub(super) fn resumable(db: &Connection, scope: &str, now: u64) -> Option<bool> {
    resumable_for(db, scope, now, 900)
}

pub(super) fn resumable_for(db: &Connection, scope: &str, now: u64, idle: u64) -> Option<bool> {
    let at:Option<u64>=db.query_row(
        "SELECT delivered_at FROM buzz_connector_turns WHERE scope=?1 ORDER BY turn DESC LIMIT 1",
        [scope],|r| r.get(0)).optional().ok()?.flatten();
    Some(
        at.and_then(|at| now.checked_sub(at))
            .is_some_and(|age| age < idle),
    )
}

#[cfg(all(feature = "acp", target_os = "linux"))]
pub(super) fn resumable_previous(
    db: &Connection,
    scope: &str,
    turn: u32,
    now: u64,
    idle: u64,
) -> Option<bool> {
    let at:u64=db.query_row("SELECT delivered_at FROM buzz_connector_turns WHERE scope=?1 AND turn=?2 AND state='delivered'",
        params![scope,turn.checked_sub(1)?], |row|row.get(0)).ok()?;
    Some(now.checked_sub(at)? < idle)
}

/// Never reclaim an unfinished turn, including after a crash. All DB errors deny.
#[cfg(test)]
pub(super) fn reserve(
    db: &mut Connection,
    id: &str,
    scope: &str,
    previous: Option<&str>,
    cap: u32,
    now: u64,
) -> Option<u32> {
    reserve_for(db, id, scope, previous, Some(cap), now, 900)
}

pub(super) fn reserve_for(
    db: &mut Connection,
    id: &str,
    scope: &str,
    previous: Option<&str>,
    cap: Option<u32>,
    now: u64,
    idle: u64,
) -> Option<u32> {
    if id.is_empty() || scope.is_empty() {
        return None;
    }
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .ok()?;
    let last = tx
        .query_row(
            "SELECT turn, state, reply_id, delivered_at FROM buzz_connector_turns
             WHERE scope = ?1 ORDER BY turn DESC LIMIT 1",
            [scope],
            |r| {
                Ok((
                    r.get::<_, u32>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<u64>>(3)?,
                ))
            },
        )
        .optional()
        .ok()?;
    let turn = match (last, previous) {
        (None, None) => 1,
        (Some((n, state, Some(reply), Some(at))), Some(parent))
            if state == "delivered" && reply == parent && now.checked_sub(at)? < idle =>
        {
            n.checked_add(1)?
        }
        _ => return None,
    };
    if cap.is_some_and(|limit| turn > limit) {
        return None;
    }
    let inserted = tx
        .execute(
            "INSERT INTO buzz_connector_turns (event_id, scope, turn, state)
         VALUES (?1, ?2, ?3, 'reserved')",
            params![id, scope, turn],
        )
        .ok()?;
    if inserted != 1 {
        return None;
    }
    tx.commit().ok()?;
    Some(turn)
}

/// Publish only after this transition commits, never within an outer transaction.
pub(super) fn stage(db: &Connection, id: &str, reply: &str) -> bool {
    db.is_autocommit()
        && !reply.is_empty()
        && matches!(
            db.execute(
                "UPDATE buzz_connector_turns SET state = 'sent_unknown', reply_id = ?2
                 WHERE event_id = ?1 AND state = 'reserved'",
                [id, reply],
            ),
            Ok(1)
        )
}

/// The caller must verify positive relay acknowledgement before calling.
pub(super) fn ack(db: &Connection, id: &str, reply: &str, now: u64) -> bool {
    db.is_autocommit()
        && matches!(
            db.execute(
                "UPDATE buzz_connector_turns SET state = 'delivered', delivered_at = ?3
                 WHERE event_id = ?1 AND state = 'sent_unknown' AND reply_id = ?2",
                params![id, reply, now],
            ),
            Ok(1)
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;
    fn reserve(
        db: &mut Connection,
        id: &str,
        scope: &str,
        parent: Option<&str>,
        cap: u32,
    ) -> Option<u32> {
        super::reserve(db, id, scope, parent, cap, 100)
    }
    fn ack(db: &Connection, id: &str, reply: &str) -> bool {
        super::ack(db, id, reply, 100)
    }

    #[test]
    fn restart_holds_reservation_and_unknown_send() {
        let dir = tempfile::tempdir().unwrap();
        let open = || {
            let db = Connection::open(dir.path().join("ledger.db")).unwrap();
            init(&db).unwrap();
            db
        };
        assert_eq!(reserve(&mut open(), "a", "x", None, 3), Some(1));
        let mut db = open();
        assert_eq!(reserve(&mut db, "a", "other", None, 3), None);
        assert_eq!(reserve(&mut db, "b", "x", None, 3), None);
        assert!(!ack(&db, "a", "r"));
        assert!(stage(&db, "a", "r"));
        drop(db);
        let mut db = open();
        assert!(!stage(&db, "a", "r2"));
        assert!(!ack(&db, "a", "wrong"));
        assert_eq!(reserve(&mut db, "b", "x", Some("r"), 3), None);
        drop(db);
        assert_eq!(reserve(&mut open(), "b", "x", Some("r"), 3), None);
    }

    #[test]
    fn only_latest_parent_and_within_cap() {
        let mut db = Connection::open_in_memory().unwrap();
        init(&db).unwrap();
        let mut next = |id, parent, cap| reserve(&mut db, id, "x", parent, cap);
        assert_eq!(next("a", None, 0), None);
        assert_eq!(next("a", Some("foreign"), 3), None);
        assert_eq!(next("a", None, 3), Some(1));
        assert!(stage(&db, "a", "r") && ack(&db, "a", "r"));
        assert_eq!(reserve(&mut db, "b", "x", None, 3), None);
        assert_eq!(reserve(&mut db, "b", "x", Some("r"), 3), Some(2));
        assert!(!stage(&db, "b", "r"));
        assert!(stage(&db, "b", "s") && ack(&db, "b", "s"));
        assert_eq!(reserve(&mut db, "c", "x", Some("r"), 3), None);
        assert_eq!(reserve(&mut db, "c", "x", Some("s"), 3), Some(3));
        assert!(stage(&db, "c", "t") && ack(&db, "c", "t"));
        assert_eq!(reserve(&mut db, "d", "x", Some("t"), 3), None);
    }

    #[test]
    fn simultaneous_first_turns_have_one_winner() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shared.db");
        init(&Connection::open(&path).unwrap()).unwrap();
        let start = Barrier::new(2);
        let race = |id| {
            let mut db = Connection::open(&path).unwrap();
            start.wait();
            reserve(&mut db, id, "x", None, 3)
        };
        std::thread::scope(|s| {
            let other = s.spawn(|| race("a"));
            let mut results = [race("b"), other.join().unwrap()];
            results.sort();
            assert_eq!(results, [None, Some(1)]);
        });
    }
}
