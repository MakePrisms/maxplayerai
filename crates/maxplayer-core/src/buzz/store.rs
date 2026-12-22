//! What the connector remembers: communities, who confirmed, and one row per message.
//! Message text is never stored. The Buzz thread holds the conversation.
use super::{Address, Incoming, Result, reach::Reach};
use rusqlite::{Connection, OptionalExtension, params};
use std::{path::Path, time::Duration};

const FAIL: &str = "could not use buzz.sqlite3 in the seller home";
/// Per rolling hour. The seller pays for the work, so one person or community cannot run it dry.
pub(super) const PER_PERSON: u64 = 10;
pub(super) const PER_SELLER: u64 = 50;

pub struct Store(Connection);

pub struct Community {
    pub address: Address,
    pub added_at: u64,
    pub completed: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum State {
    /// Needs the person's confirmation.
    Waiting,
    Queued,
    Running,
    /// Nothing was delivered; the person was told why.
    Failed,
    /// Over the hourly limit. Does not count toward it.
    Limited,
    /// Someone else's message in a thread; never makes them its owner.
    Outside,
}

impl State {
    fn name(self) -> &'static str {
        match self {
            Self::Waiting => "waiting",
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Failed => "failed",
            Self::Limited => "limited",
            Self::Outside => "outside",
        }
    }
}

/// A stored message's place in Buzz, enough to answer it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Place {
    pub source: String,
    pub channel: String,
    pub root: String,
}

impl Store {
    pub fn open(home: &Path) -> Result<Self> {
        let path = home.join("buzz.sqlite3");
        let db = Connection::open(&path).map_err(|_| FAIL)?;
        db.busy_timeout(Duration::from_secs(5)).map_err(|_| FAIL)?;
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS communities(host TEXT PRIMARY KEY, added_at INTEGER NOT NULL,
                invited INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE IF NOT EXISTS removed(host TEXT PRIMARY KEY);
             CREATE TABLE IF NOT EXISTS settings(name TEXT PRIMARY KEY, value INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS people(host TEXT NOT NULL, author TEXT NOT NULL, at INTEGER NOT NULL,
                PRIMARY KEY(host, author));
             CREATE TABLE IF NOT EXISTS turns(source TEXT PRIMARY KEY, host TEXT NOT NULL, channel TEXT NOT NULL,
                root TEXT NOT NULL, author TEXT NOT NULL, at INTEGER NOT NULL, state TEXT NOT NULL,
                replies TEXT NOT NULL DEFAULT '');
             CREATE INDEX IF NOT EXISTS turns_thread ON turns(host, root);
             CREATE INDEX IF NOT EXISTS turns_at ON turns(at);",
        )
        .map_err(|_| FAIL)?;
        // Homes from earlier builds. Fails when the column is already there, so look for it after.
        let _ = db.execute(
            "ALTER TABLE communities ADD COLUMN invited INTEGER NOT NULL DEFAULT 0",
            [],
        );
        db.prepare("SELECT invited FROM communities")
            .map_err(|_| FAIL)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
                .map_err(|_| FAIL)?;
        }
        Ok(Self(db))
    }

    fn run(&self, sql: &str, args: impl rusqlite::Params) -> Result<usize> {
        self.0.execute(sql, args).map_err(|_| FAIL)
    }

    fn rows<T>(
        &self,
        sql: &str,
        args: impl rusqlite::Params,
        read: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
    ) -> Result<Vec<T>> {
        let mut query = self.0.prepare(sql).map_err(|_| FAIL)?;
        let rows = query.query_map(args, read).map_err(|_| FAIL)?;
        rows.collect::<rusqlite::Result<_>>().map_err(|_| FAIL)
    }

    /// The operator adds a community. False when it was already there.
    pub fn add(&self, address: &Address, now: u64) -> Result<bool> {
        self.run("DELETE FROM removed WHERE host=?1", [address.host()])?;
        let new = self.run(
            "INSERT OR IGNORE INTO communities(host, added_at) VALUES(?1,?2)",
            params![address.host(), now],
        )?;
        // One that came from an invite is the operator's own from here on.
        self.run(
            "UPDATE communities SET invited=0 WHERE host=?1",
            [address.host()],
        )?;
        Ok(new == 1)
    }

    /// Joined from an invite. False when the operator meanwhile turned invites off or removed the
    /// community: joining takes a while, and what they said last counts.
    pub(super) fn add_invited(&self, address: &Address, now: u64) -> Result<bool> {
        self.run(
            "INSERT OR IGNORE INTO communities(host, added_at, invited) SELECT ?1,?2,1
             WHERE EXISTS (SELECT 1 FROM settings WHERE name='invites' AND value=1)
             AND NOT EXISTS (SELECT 1 FROM removed WHERE host=?1)",
            params![address.host(), now],
        )?;
        Ok(self.has(address))
    }

    /// Only a community the operator added may be on a private network.
    pub(super) fn reach(&self, address: &Address) -> Reach {
        let own = self.0.query_row(
            "SELECT invited=0 FROM communities WHERE host=?1",
            [address.host()],
            |r| r.get(0),
        );
        if address.hosted() || own.unwrap_or(false) {
            Reach::Any
        } else {
            Reach::Public
        }
    }

    /// Whether invites from the website are accepted without asking the operator.
    pub fn invites(&self) -> Result<bool> {
        self.0
            .query_row("SELECT value FROM settings WHERE name='invites'", [], |r| {
                r.get(0)
            })
            .optional()
            .map(|on| on.unwrap_or(false))
            .map_err(|_| FAIL)
    }

    pub fn set_invites(&self, on: bool) -> Result<()> {
        self.run("INSERT OR REPLACE INTO settings VALUES('invites',?1)", [on])
            .map(drop)
    }

    /// The operator took the seller out, so an invite must not bring it back.
    pub(super) fn was_removed(&self, address: &Address) -> Result<bool> {
        self.0
            .query_row(
                "SELECT 1 FROM removed WHERE host=?1",
                [address.host()],
                |_| Ok(()),
            )
            .optional()
            .map(|row| row.is_some())
            .map_err(|_| FAIL)
    }

    /// Stops the seller there and forgets who confirmed. False when it was not there.
    pub fn remove(&self, address: &Address) -> Result<bool> {
        self.run("INSERT OR IGNORE INTO removed VALUES(?1)", [address.host()])?;
        self.run("DELETE FROM people WHERE host=?1", [address.host()])?;
        self.run("DELETE FROM communities WHERE host=?1", [address.host()])
            .map(|n| n == 1)
    }

    pub fn communities(&self) -> Result<Vec<Community>> {
        let rows = self.rows(
            "SELECT host, added_at, (SELECT count(*) FROM turns t WHERE t.host=c.host AND state='done')
             FROM communities c ORDER BY host",
            [],
            |r| Ok((r.get::<_, String>(0)?, r.get(1)?, r.get(2)?)),
        )?;
        rows.into_iter()
            .map(|(host, added_at, completed)| {
                Ok(Community {
                    address: Address::parse(&host)?,
                    added_at,
                    completed,
                })
            })
            .collect()
    }

    pub(super) fn has(&self, address: &Address) -> bool {
        self.0
            .query_row(
                "SELECT 1 FROM communities WHERE host=?1",
                [address.host()],
                |_| Ok(()),
            )
            .is_ok()
    }

    pub(super) fn seen(&self, source: &str) -> Result<bool> {
        self.0
            .query_row("SELECT 1 FROM turns WHERE source=?1", [source], |_| Ok(()))
            .optional()
            .map(|row| row.is_some())
            .map_err(|_| FAIL)
    }

    /// The person a thread belongs to, while it had a message since cutoff.
    pub(super) fn owner(&self, at: &Address, root: &str, cutoff: u64) -> Result<Option<String>> {
        self.0
            .query_row(
                "SELECT author FROM turns WHERE host=?1 AND root=?2 AND state NOT IN ('limited','outside')
                 AND (SELECT max(at) FROM turns WHERE host=?1 AND root=?2 AND state NOT IN ('limited','outside')) >= ?3
                 ORDER BY at DESC, rowid DESC LIMIT 1",
                params![at.host(), root, cutoff],
                |r| r.get(0),
            )
            .optional()
            .map_err(|_| FAIL)
    }

    /// Record a message once. False when it is a repeat.
    pub(super) fn insert(
        &self,
        at: &Address,
        m: &Incoming,
        state: State,
        now: u64,
    ) -> Result<bool> {
        self.run(
            "INSERT OR IGNORE INTO turns(source,host,channel,root,author,at,state) VALUES(?1,?2,?3,?4,?5,?6,?7)",
            params![
                m.event.id.to_hex(),
                at.host(),
                m.channel.to_string(),
                m.root.to_hex(),
                m.event.pubkey.to_hex(),
                now,
                state.name()
            ],
        )
        .map(|n| n == 1)
    }

    pub(super) fn set(&self, source: &str, state: State) -> Result<()> {
        self.run(
            "UPDATE turns SET state=?2 WHERE source=?1",
            params![source, state.name()],
        )
        .map(drop)
    }

    pub(super) fn done(&self, source: &str, replies: &[String]) -> Result<()> {
        self.run(
            "UPDATE turns SET state='done', replies=?2 WHERE source=?1",
            params![source, replies.join(" ")],
        )
        .map(drop)
    }

    pub(super) fn over_limit(&self, author: &str, now: u64) -> Result<bool> {
        let (mine, all): (u64, u64) = self
            .0
            .query_row(
                "SELECT count(*) FILTER (WHERE author=?1), count(*) FROM turns
                 WHERE at>?2 AND state NOT IN ('limited','outside')",
                params![author, now.saturating_sub(3600)],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(|_| FAIL)?;
        Ok(mine >= PER_PERSON || all >= PER_SELLER)
    }

    /// Whether this person already got a notice of this kind in the last hour.
    pub(super) fn told(&self, author: &str, state: State, now: u64) -> Result<bool> {
        self.0
            .query_row(
                "SELECT 1 FROM turns WHERE author=?1 AND state=?2 AND at>?3 LIMIT 1",
                params![author, state.name(), now.saturating_sub(3600)],
                |_| Ok(()),
            )
            .optional()
            .map(|row| row.is_some())
            .map_err(|_| FAIL)
    }

    pub(super) fn confirmed(&self, at: &Address, author: &str) -> Result<bool> {
        self.0
            .query_row(
                "SELECT 1 FROM people WHERE host=?1 AND author=?2",
                [at.host(), author],
                |_| Ok(()),
            )
            .optional()
            .map(|row| row.is_some())
            .map_err(|_| FAIL)
    }

    /// Remember the confirmation and hand back what was waiting for it, oldest first.
    pub(super) fn confirm(
        &self,
        at: &Address,
        author: &str,
        cutoff: u64,
        now: u64,
    ) -> Result<Vec<Place>> {
        let waiting = self.places(
            "SELECT source,channel,root FROM turns WHERE host=?1 AND author=?2 AND state='waiting' AND at>=?3
             ORDER BY at, rowid",
            params![at.host(), author, cutoff],
        )?;
        self.run(
            "INSERT OR IGNORE INTO people VALUES(?1,?2,?3)",
            params![at.host(), author, now],
        )?;
        self.run(
            "UPDATE turns SET state='queued', at=?3 WHERE host=?1 AND author=?2 AND state='waiting'",
            params![at.host(), author, now],
        )?;
        Ok(waiting)
    }

    /// Work a stopped process left behind. Marked failed, so it is reported once.
    pub(super) fn interrupted(&self, at: &Address) -> Result<Vec<Place>> {
        let left = self.places(
            "SELECT source,channel,root FROM turns WHERE host=?1 AND state IN ('queued','running') ORDER BY at, rowid",
            [at.host()],
        )?;
        self.run(
            "UPDATE turns SET state='failed' WHERE host=?1 AND state IN ('queued','running')",
            [at.host()],
        )?;
        Ok(left)
    }

    fn places(&self, sql: &str, args: impl rusqlite::Params) -> Result<Vec<Place>> {
        self.rows(sql, args, |r| {
            Ok(Place {
                source: r.get(0)?,
                channel: r.get(1)?,
                root: r.get(2)?,
            })
        })
    }

    /// Answered messages of a thread as (message id, reply ids), newest first.
    pub(super) fn history(
        &self,
        at: &Address,
        root: &str,
        limit: usize,
    ) -> Result<Vec<(String, Vec<String>)>> {
        self.rows(
            "SELECT source,replies FROM turns WHERE host=?1 AND root=?2 AND state='done'
             ORDER BY at DESC, rowid DESC LIMIT ?3",
            params![at.host(), root, limit],
            |r| {
                let replies: String = r.get(1)?;
                Ok((
                    r.get(0)?,
                    replies.split_whitespace().map(str::to_owned).collect(),
                ))
            },
        )
    }

    /// Threads with a message since cutoff, most recent first, in communities still served.
    pub(super) fn threads(&self, cutoff: u64) -> Result<Vec<(String, String)>> {
        self.rows(
            "SELECT host, root FROM turns WHERE state NOT IN ('limited','outside')
             AND host IN (SELECT host FROM communities)
             GROUP BY host, root HAVING max(at)>=?1 ORDER BY max(at) DESC",
            [cutoff],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
    }
}
