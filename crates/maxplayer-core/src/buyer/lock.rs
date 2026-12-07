//! Exclusive per-home process lock.
//!
//! The buyer holds an OS advisory lock (`flock(LOCK_EX | LOCK_NB)`) on
//! `$MAXPLAYER_HOME/buyer.lock` for its whole lifetime. This is the money-safety
//! keystone of the buyer: it guarantees a single owner of the wallet, identity,
//! and state DB per home. A second daemon on the same home fails closed here —
//! before it ever opens `cdk-wallet.sqlite` — so two processes can never select
//! proofs or sign concurrently.
//!
//! `flock` locks the open file description, so a second independent
//! `open()` + `flock(LOCK_NB)` on the same path is refused even from within the
//! same process (this is what the exclusivity test exercises). The lock is
//! released automatically when the held descriptor closes (process exit or
//! `Drop`), including on crash — no stale lock file to reap.

use std::fs::{File, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

/// A held exclusive lock. Keep it alive for as long as the buyer owns the home;
/// dropping it (or exiting) releases the OS lock.
#[derive(Debug)]
pub struct HomeLock {
    path: PathBuf,
    // Held for the RAII lifetime: `Drop` unlocks the flock, then the descriptor closes.
    _file: File,
}

/// Failure to acquire the home lock.
#[derive(Debug)]
pub enum LockError {
    /// The lock file could not be opened/created.
    Open(String),
    /// Another live daemon already holds the lock for this home (fail closed).
    Held { path: PathBuf },
    /// The lock syscall itself failed for an unexpected reason.
    Flock(String),
}

impl std::fmt::Display for LockError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Open(message) => write!(formatter, "buyer lock open error: {message}"),
            Self::Held { path } => write!(
                formatter,
                "another maxplayer buyer already owns this home (lock held: {}); refusing to start a second owner",
                path.display()
            ),
            Self::Flock(message) => write!(formatter, "buyer lock flock error: {message}"),
        }
    }
}

impl std::error::Error for LockError {}

impl HomeLock {
    /// Take the exclusive lock at `path`, or fail closed if it is already held.
    ///
    /// Never blocks: uses the non-blocking `LOCK_NB` variant so a busy home is
    /// reported immediately as [`LockError::Held`] rather than hanging.
    pub fn acquire(path: impl AsRef<Path>) -> Result<Self, LockError> {
        let path = path.as_ref().to_path_buf();
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(&path)
            .map_err(|error| LockError::Open(error.to_string()))?;

        // Safety: `flock` is a plain libc call on a valid, owned descriptor. The
        // descriptor outlives the call (held by `file`).
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            let error = std::io::Error::last_os_error();
            return match error.raw_os_error() {
                Some(code) if code == libc::EWOULDBLOCK => Err(LockError::Held { path }),
                _ => Err(LockError::Flock(error.to_string())),
            };
        }

        Ok(Self { path, _file: file })
    }

    /// The lock file path (diagnostic).
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for HomeLock {
    /// Unlock explicitly instead of relying on the close: a child that another thread is spawning
    /// holds a copy of every descriptor until it execs, and a close alone leaves the flock held
    /// through that copy. `LOCK_UN` releases it for every copy at once.
    fn drop(&mut self) {
        // Safety: plain libc call on the descriptor `_file` still owns.
        unsafe { libc::flock(self._file.as_raw_fd(), libc::LOCK_UN) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    fn temp_lock(label: &str) -> PathBuf {
        let id = NEXT.fetch_add(1, Ordering::SeqCst);
        std::env::temp_dir().join(format!("maxplayer-buyer-lock-{label}-{}-{id}.lock", std::process::id()))
    }

    #[test]
    fn second_acquire_fails_closed_while_first_is_held() {
        let path = temp_lock("exclusive");
        let _ = std::fs::remove_file(&path);

        let first = HomeLock::acquire(&path).expect("first acquire");
        let second = HomeLock::acquire(&path);
        assert!(
            matches!(second, Err(LockError::Held { .. })),
            "second acquire must fail closed while first is held, got {second:?}"
        );

        // Releasing the first lets a fresh acquire succeed — the lock is not stale.
        drop(first);
        let third = HomeLock::acquire(&path).expect("acquire after release");
        drop(third);
        let _ = std::fs::remove_file(&path);
    }

    /// Dropping the lock frees it at once even while another copy of its descriptor is open, as in
    /// a child another thread is spawning. RED ON REVERT: remove `Drop` and the copy keeps it.
    #[test]
    fn a_dropped_lock_is_free_while_a_spawning_child_still_holds_a_copy() {
        let path = temp_lock("inherited-copy");
        let _ = std::fs::remove_file(&path);
        let held = HomeLock::acquire(&path).expect("acquire");
        // Safety: dup of a valid descriptor; the copy shares the open file description.
        let copy = unsafe { libc::dup(held._file.as_raw_fd()) };
        assert!(copy >= 0, "dup");
        drop(held);
        let again = HomeLock::acquire(&path).expect("a new daemon takes it while the copy is open");
        drop(again);
        // Safety: closes the descriptor this test dup'd above.
        unsafe { libc::close(copy) };
        let _ = std::fs::remove_file(&path);
    }
}
