//! First-turn free buyer admission and durable local handoff. One private DB per
//! deployment, shared by all channels and workers. No wallet or network calls.
//! Run on a blocking worker, never on the relay event loop. Caller supplies
//! trusted time, pinned origin, current link/membership and latest heartbeat.
//! Keep the channel authorization snapshot valid until local handoff commits.
use super::{Association, Question};
use crate::private_content::{
    self as pc, builders::PreparedOffer, runtime::Policy, store::ContentStore, wire, Error,
    PreparedContent, Result,
};
use nostr_sdk::{Event, EventId, Keys, PublicKey, Timestamp};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use std::path::Path;

const PER_KEY: u64 = 5;
const PER_ROOM: u64 = 20;
const MAX_PENDING: u64 = 1024;

fn seconds(now: Timestamp) -> Result<i64> {
    let t = i64::try_from(now.as_secs()).map_err(|_| Error("invalid Buzz time"))?;
    t.checked_add(900).ok_or(Error("invalid Buzz time"))?;
    Ok(t)
}

pub(super) fn only_seller(tags: &wire::Tags, seller: PublicKey) -> bool {
    tags.participants.len() == 1 && tags.participants.contains(&seller.to_hex())
}

fn db_error(_: rusqlite::Error) -> Error {
    Error("Buzz buyer database failure")
}

pub struct FreeBuyer {
    db: Connection,
}
/// No charge or new job on duplicate delivery, including after restart.
#[derive(Debug, PartialEq, Eq)]
pub enum Admission {
    Queued(EventId),
    Duplicate,
}

fn check_enabled(db: &Connection) -> Result<()> {
    let enabled: i64 = db
        .query_row("SELECT enabled FROM buzz_control WHERE id=1", [], |r| {
            r.get(0)
        })
        .map_err(db_error)?;
    if enabled != 1 {
        return Err(Error("Buzz dispatch paused"));
    }
    Ok(())
}

impl FreeBuyer {
    /// Use a dedicated file under the private buyer home. New stores start paused.
    pub fn open(path: &Path) -> Result<Self> {
        let db = ContentStore::private_connection(path)?;
        db.busy_timeout(std::time::Duration::from_secs(2))
            .map_err(db_error)?;
        db.execute_batch("PRAGMA synchronous=FULL;
        CREATE TABLE IF NOT EXISTS buzz_control(id INTEGER PRIMARY KEY CHECK(id=1),enabled INTEGER NOT NULL);
        INSERT OR IGNORE INTO buzz_control VALUES(1,0);
        CREATE TABLE IF NOT EXISTS buzz_requests(
          question TEXT PRIMARY KEY, member TEXT NOT NULL, room TEXT NOT NULL,
          generation TEXT NOT NULL, seller TEXT NOT NULL, buyer TEXT NOT NULL,
          admitted INTEGER NOT NULL, offer TEXT UNIQUE NOT NULL,
          carrier TEXT, envelope TEXT, CHECK((carrier IS NULL)=(envelope IS NULL)));
        CREATE TABLE IF NOT EXISTS buzz_leases(
          question TEXT PRIMARY KEY, token TEXT NOT NULL, until_sec INTEGER NOT NULL);
        CREATE INDEX IF NOT EXISTS buzz_member_time ON buzz_requests(member,admitted);
        CREATE INDEX IF NOT EXISTS buzz_room_time ON buzz_requests(room,admitted);
        CREATE INDEX IF NOT EXISTS buzz_pending ON buzz_requests(admitted) WHERE carrier IS NOT NULL;").map_err(db_error)?;
        Ok(Self { db })
    }

    /// Operator only. Pauses new admissions and handoffs, not already sent work.
    pub fn set_enabled(&mut self, enabled: bool) -> Result<()> {
        if self
            .db
            .execute("UPDATE buzz_control SET enabled=? WHERE id=1", [enabled])
            .map_err(db_error)?
            != 1
        {
            return Err(Error("missing Buzz control"));
        }
        Ok(())
    }

    /// Only signed, eligible first turns. The SQL write lock serializes all
    /// quota checks, replay checks and creation of the immutable outbox row.
    pub fn admit(
        &mut self,
        scope: &Association,
        origin: PublicKey,
        question: &Event,
        heartbeat: &Event,
        now: Timestamp,
        keys: &Keys,
        policy: &Policy,
    ) -> Result<Admission> {
        self.admit_for(scope, origin, question, heartbeat, now, keys, policy, 300)
    }

    /// Opt in only for upgraded sellers. The default session startup budget
    /// needs 720s remaining; leave three minutes for review and claim.
    pub fn admit_session(
        &mut self,
        scope: &Association,
        origin: PublicKey,
        question: &Event,
        heartbeat: &Event,
        now: Timestamp,
        keys: &Keys,
        policy: &Policy,
    ) -> Result<Admission> {
        self.admit_for(scope, origin, question, heartbeat, now, keys, policy, 900)
    }

    fn admit_for(
        &mut self,
        scope: &Association,
        origin: PublicKey,
        question: &Event,
        heartbeat: &Event,
        now: Timestamp,
        keys: &Keys,
        policy: &Policy,
        lifetime: u64,
    ) -> Result<Admission> {
        let t = seconds(now)?;
        let q = scope.admit(origin, question, heartbeat, now)?;
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        check_enabled(&tx)?;
        let id = q.id().to_hex();
        let seen: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM buzz_requests WHERE question=?)",
                [&id],
                |r| r.get(0),
            )
            .map_err(db_error)?;
        if seen {
            return Ok(Admission::Duplicate);
        }

        let member = scope.member.to_hex();
        let room = format!("{}:{}", scope.community.to_hex(), scope.channel);
        let (by_key, by_room): (u64, u64) = tx
            .query_row(
                "SELECT
          (SELECT COUNT(*) FROM buzz_requests WHERE member=?1 AND admitted>?3),
          (SELECT COUNT(*) FROM buzz_requests WHERE room=?2 AND admitted>?3)",
                params![member, room, t - 60],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(db_error)?;
        if by_key >= PER_KEY || by_room >= PER_ROOM {
            return Err(Error("Buzz request limit reached"));
        }
        tx.execute("DELETE FROM buzz_leases WHERE until_sec<=?", [t])
            .map_err(db_error)?;
        // Clear stale payloads without freeing question IDs or quota slots.
        tx.execute("UPDATE buzz_requests SET carrier=NULL,envelope=NULL WHERE carrier IS NOT NULL AND admitted<?",[t-60]).map_err(db_error)?;
        let pending: u64 = tx
            .query_row(
                "SELECT COUNT(*) FROM buzz_requests WHERE carrier IS NOT NULL",
                [],
                |r| r.get(0),
            )
            .map_err(db_error)?;
        if pending >= MAX_PENDING {
            return Err(Error("Buzz queue full"));
        }
        let prepared = q.prepare(
            scope,
            keys,
            policy,
            &pc::random_id()?,
            Timestamp::from(now.as_secs() + lifetime),
        )?;
        let task = prepared.task.ok_or(Error("missing private Buzz task"))?;
        let carrier = serde_json::to_string(&prepared.event)
            .map_err(|_| Error("invalid private Buzz offer"))?;
        let offer = prepared.event.id;
        tx.execute("INSERT INTO buzz_requests(question,member,room,generation,seller,buyer,admitted,offer,carrier,envelope)
           VALUES(?,?,?,?,?,?,?,?,?,?)",params![id,member,room,scope.generation.to_hex(),scope.seller.to_hex(),scope.buyer.to_hex(),t,offer.to_hex(),carrier,task.envelope()]).map_err(db_error)?;
        tx.commit().map_err(db_error)?;
        Ok(Admission::Queued(offer))
    }

    /// Recover the next bounded batch of original signed event IDs to resolve
    /// against the authorized relay. Never treat stored rows as permissions.
    pub fn pending(&self, now: Timestamp) -> Result<Vec<EventId>> {
        let t = seconds(now)?;
        check_enabled(&self.db)?;
        let mut stmt=self.db.prepare("SELECT question FROM buzz_requests WHERE carrier IS NOT NULL AND admitted BETWEEN ?1 AND ?2 AND NOT EXISTS (SELECT 1 FROM buzz_leases l WHERE l.question=buzz_requests.question AND l.until_sec>?2) ORDER BY admitted,question LIMIT 1024").map_err(db_error)?;
        let ids = stmt
            .query_map(params![t - 60, t], |r| r.get::<_, String>(0))
            .map_err(db_error)?;
        ids.map(|id| {
            EventId::from_hex(&id.map_err(db_error)?).map_err(|_| Error("invalid Buzz question id"))
        })
        .collect()
    }

    /// The sink must be a bounded, idempotent LOCAL enqueue keyed by offer id,
    /// never network I/O. A crash after enqueue replays exactly the same bytes.
    /// Retain the original admission time for reply verification. A downstream
    /// publisher must recheck stop, association and free terms before sending.
    /// Committing a 5s lease authorizes this local attempt. No writer lock
    /// crosses the callback. An expired lease may redeliver the SAME offer;
    /// the durable sink must deduplicate it and never publish inline.
    pub fn handoff(
        &mut self,
        scope: &Association,
        origin: PublicKey,
        question: &Event,
        beat: &Event,
        now: Timestamp,
        policy: &Policy,
        enqueue: impl FnOnce(&Question, PreparedOffer) -> Result<()>,
    ) -> Result<()> {
        let t = seconds(now)?;
        let mut q = scope.admit(origin, question, beat, now)?;
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        check_enabled(&tx)?;
        let id = q.id().to_hex();
        let (at,oid,carrier,envelope):(u64,String,String,String)=tx.query_row(
            "SELECT admitted,offer,carrier,envelope FROM buzz_requests
             WHERE question=? AND member=? AND room=? AND generation=? AND seller=? AND buyer=? AND carrier IS NOT NULL",
             params![id,scope.member.to_hex(),format!("{}:{}",scope.community.to_hex(),scope.channel),scope.generation.to_hex(),scope.seller.to_hex(),scope.buyer.to_hex()],
             |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).optional().map_err(db_error)?.ok_or(Error("no matching pending Buzz request"))?;
        if at > now.as_secs() || now.as_secs() - at > 60 {
            return Err(Error("expired Buzz request"));
        }
        q.admitted = Timestamp::from(at);
        let event: Event =
            serde_json::from_str(&carrier).map_err(|_| Error("invalid Buzz offer"))?;
        let task = PreparedContent::decode(&envelope)?;
        let tags = wire::validate_private(&event, &policy.host)?;
        if event.id.to_hex() != oid
            || event.pubkey != scope.buyer
            || tags.get("amount") != Some("0")
            || tags.get("param:payment") != Some("none")
            || tags.get("visibility") != Some("private")
            || tags.get("discovery") != Some("targeted")
            || !only_seller(&tags, scope.seller)
            || task.body().buzz_question_v1.as_deref() != Some(q.original.as_str())
            || task.body().text != q.prompt
            || !task.body().attachments.is_empty()
        {
            return Err(Error("invalid Buzz outbox binding"));
        }
        wire::bind_content(
            &task,
            &event,
            &event,
            None,
            None,
            None,
            &policy.service,
            &policy.host,
        )?;
        let token = pc::random_id()?;
        let claimed = tx
            .execute(
                "INSERT INTO buzz_leases(question,token,until_sec) VALUES(?1,?2,?3)
            ON CONFLICT(question) DO UPDATE SET token=excluded.token,until_sec=excluded.until_sec
            WHERE buzz_leases.until_sec<=?4",
                params![id, token, t + 5, t],
            )
            .map_err(db_error)?;
        if claimed != 1 {
            return Err(Error("Buzz handoff already leased"));
        }
        tx.commit().map_err(db_error)?;
        let outcome = enqueue(
            &q,
            PreparedOffer {
                event,
                task: Some(task),
            },
        );
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        if tx
            .execute(
                "DELETE FROM buzz_leases WHERE question=? AND token=?",
                params![id, token],
            )
            .map_err(db_error)?
            != 1
        {
            return Err(Error("Buzz handoff lease lost"));
        }
        if outcome.is_ok() && tx.execute(
            "UPDATE buzz_requests SET carrier=NULL,envelope=NULL WHERE question=? AND offer=? AND carrier IS NOT NULL",
            params![id,oid],
        ).map_err(db_error)? != 1 {
            return Err(Error("Buzz handoff changed"));
        }
        tx.commit().map_err(db_error)?;
        outcome
    }
}

#[cfg(test)]
mod bounds_tests {
    use super::*;
    #[test]
    fn bound_times_include_deadline_headroom() {
        let last = i64::MAX as u64 - 900;
        assert_eq!(seconds(Timestamp::from(last)).unwrap(), last as i64);
        for bad in [last + 1, u64::MAX] {
            assert!(seconds(Timestamp::from(bad)).is_err());
        }
    }
}
