//! Exclusive per-home process lock for the seller node.
//!
//! The node holds an OS advisory lock (`flock(LOCK_EX | LOCK_NB)`) on
//! `$MAXPLAYER_HOME/seller.lock` for its whole lifetime. This is the money-safety keystone: it
//! guarantees a single owner of the receiving wallet, the seller identity, and the lifecycle DB
//! per home. A second node on the same home fails closed here — before it ever opens the wallet —
//! so two processes can never sign or redeem proofs concurrently.
//!
//! `flock` locks the open file description, so a second independent `open()` + `flock(LOCK_NB)` on
//! the same path is refused even from within the same process. The lock releases automatically when
//! the held descriptor closes (process exit or `Drop`), including on crash — no stale lock to reap.
//!
//! This mirrors the buyer's home lock; the two are kept separate on purpose — a shared node core is
//! deferred until both consumers are proven (issue #131).

use std::fs::{File, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

/// A held exclusive lock. Keep it alive for as long as the node owns the home; dropping it (or
/// exiting) releases the OS lock.
#[derive(Debug)]
pub struct HomeLock {
    path: PathBuf,
    // Held for the RAII lifetime: closing the descriptor releases the flock.
    _file: File,
}

/// Failure to acquire the home lock.
#[derive(Debug)]
pub enum LockError {
    /// The lock file could not be opened/created.
    Open(String),
    /// Another live node already holds the lock for this home (fail closed). `holder` is the pid of
    /// the process holding it when it could be identified from here, so the refusal can name it.
    Held { path: PathBuf, holder: Option<u32> },
    /// The lock syscall itself failed for an unexpected reason.
    Flock(String),
}

impl std::fmt::Display for LockError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Open(message) => write!(formatter, "seller lock open error: {message}"),
            Self::Held { path, holder } => {
                formatter.write_str(&held_message(path, *holder, HOLDER_CONFIRMED))
            }
            Self::Flock(message) => write!(formatter, "seller lock flock error: {message}"),
        }
    }
}

impl std::error::Error for LockError {}

/// Whether [`identify_holder`] proves its pid holds the lock. On Linux it does (`/proc` shows the
/// pid has the lock file open, or the kernel's lock table names it). Elsewhere it only knows the pid
/// the holder recorded is alive and ours to signal, which a reused pid also passes, so the refusal
/// must not tell anyone to `kill` it.
#[cfg(target_os = "linux")]
const HOLDER_CONFIRMED: bool = true;
#[cfg(not(target_os = "linux"))]
const HOLDER_CONFIRMED: bool = false;

/// Why no holder was named. On Linux the kernel's lock table names any holder visible from here, so
/// only another user's or a container's process is missed. Elsewhere a seller that is still
/// starting (or predates #1299) has recorded no pid yet, so that is the likelier case.
#[cfg(target_os = "linux")]
const UNIDENTIFIED_WHY: &str = "another OS user or a container";
#[cfg(not(target_os = "linux"))]
const UNIDENTIFIED_WHY: &str =
    "it has not recorded its pid yet, or it runs as another OS user or in a container";

/// A path as one POSIX shell word, so a copied command works for a home with spaces or quotes.
fn shell_word(text: &str) -> String {
    let plain = !text.is_empty()
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"/._-+:,@%=~".contains(&byte));
    if plain {
        text.to_owned()
    } else {
        format!("'{}'", text.replace('\'', "'\\''"))
    }
}

/// The refusal for a held lock. `confirmed` is whether `holder` is proven to hold it
/// ([`HOLDER_CONFIRMED`]); an unproven pid gets a check-first hint and no `kill`.
fn held_message(path: &Path, holder: Option<u32>, confirmed: bool) -> String {
    let mut message = format!(
        "another maxplayer seller already owns this home (lock held: {}); refusing to start a second owner",
        path.display()
    );
    // A flock is released by the kernel when its holder exits, so a refusal always means a LIVE
    // process holds it (an old seller still running after an upgrade, a second terminal, a
    // supervisor's copy). Say which one and how to stop it.
    let drain = match path.parent() {
        Some(home) if !home.as_os_str().is_empty() => {
            format!("maxplayer seller drain --home {}", shell_word(&home.to_string_lossy()))
        }
        _ => "maxplayer seller drain".to_owned(),
    };
    let lock = shell_word(&path.to_string_lossy());
    match holder {
        Some(pid) if confirmed => message.push_str(&format!(
            ". It is held by pid {pid}: stop that seller first, with `{drain}` (finishes in-flight \
             jobs, which can take until their deadlines, then exits) or `kill {pid}` (stops it now), then start again"
        )),
        // `seller drain` signals the RECORDED pid, so it is only safe once that pid is shown to hold
        // the lock; otherwise the holder the inspector names is the one to stop.
        Some(pid) => message.push_str(&format!(
            ". The seller that took it recorded pid {pid}, which is still running, but this platform \
             cannot confirm that pid holds the lock (a pid can be reused): check with \
             `{FIND_HOLDER} {lock}`. If it lists pid {pid}, stop that seller with `{drain}` \
             (finishes in-flight jobs, which can take until their deadlines, then exits); if it lists \
             another process, stop that one instead and do not run `seller drain`, which signals pid \
             {pid}. Then start again"
        )),
        None => message.push_str(&format!(
            ". Its holder could not be identified from here ({UNIDENTIFIED_WHY}); find it with \
             `{FIND_HOLDER} {lock}` and stop it, or run `{drain}` where it runs, then start again"
        )),
    }
    message
}

impl HomeLock {
    /// Take the exclusive lock at `path`, or fail closed if it is already held.
    ///
    /// Never blocks: uses the non-blocking `LOCK_NB` variant so a busy home is reported immediately
    /// as [`LockError::Held`] rather than hanging.
    pub fn acquire(path: impl AsRef<Path>) -> Result<Self, LockError> {
        let path = path.as_ref().to_path_buf();
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(&path)
            .map_err(|error| LockError::Open(error.to_string()))?;

        // #1299: `seller drain`'s probe ([`holder`]) takes a SHARED lock for a few microseconds. A
        // starter that lands in exactly that instant would read it as another owner, so a refusal is
        // retried briefly: a real holder still fails closed in well under 10 ms, never a hang.
        let mut attempts = 0u8;
        loop {
            // Safety: `flock` is a plain libc call on a valid, owned descriptor. The descriptor
            // outlives the call (held by `file`).
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if rc == 0 {
                break;
            }
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::EWOULDBLOCK) {
                return Err(LockError::Flock(error.to_string()));
            }
            attempts += 1;
            if attempts >= 5 {
                // Close our own descriptor first: `identify_holder` confirms a pid by its open
                // descriptor on the lock file, and ours would confirm a recorded pid that happens to
                // equal our own (two containers' PID 1 sharing a home) as the holder.
                drop(file);
                let holder = identify_holder(&path);
                return Err(LockError::Held { path, holder });
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }

        // #1299: clear any pid a previous holder left behind (a crash skips the clear on drop). The
        // pid is NOT written here: a node records it with [`Self::record_pid`] only once it can take
        // SIGUSR1 as a drain, so until then `seller drain` sees "no pid recorded" and sends nothing,
        // rather than a signal whose default disposition would kill a node that is still booting.
        let _ = file.set_len(0);

        Ok(Self { path, _file: file })
    }

    /// #1299: record this process's pid in the lock file, so `maxplayer seller drain` can find it.
    /// Call only once SIGUSR1 is handled as a drain (see
    /// [`crate::seller_node::shutdown::spawn_drain_signal_listener`]).
    pub fn record_pid(&self) -> std::io::Result<()> {
        use std::io::{Seek, Write};
        let mut file = &self._file;
        file.set_len(0)?;
        file.seek(std::io::SeekFrom::Start(0))?;
        file.write_all(format!("{}\n", std::process::id()).as_bytes())
    }

    /// The lock file path (diagnostic).
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for HomeLock {
    /// #1299: clear the recorded pid while the lock is still ours, so a stale pid never outlives the
    /// node (an older binary that takes the lock next would otherwise leave it readable).
    ///
    /// Then unlock explicitly instead of relying on the close: a child that another thread is
    /// spawning holds a copy of every descriptor until it execs, and a close alone leaves the flock
    /// held through that copy. `LOCK_UN` releases it for every copy at once.
    fn drop(&mut self) {
        let _ = self._file.set_len(0);
        // Safety: plain libc call on the descriptor `_file` still owns.
        unsafe { libc::flock(self._file.as_raw_fd(), libc::LOCK_UN) };
    }
}

/// The pid of the live process holding the seller lock at `path`, for the refusal message.
///
/// Prefers the pid the node recorded (`record_pid`), confirmed on Linux by that pid having the lock
/// file open. A node still booting, or one older than #1299, records nothing: on Linux the kernel's
/// lock table (`/proc/locks`) still names the process that took the flock, so that is read next, and
/// its pid is confirmed the same way. `None` when neither identifies a holder visible from here.
fn identify_holder(path: &Path) -> Option<u32> {
    #[cfg(target_os = "linux")]
    {
        identify_holder_reading(path, || std::fs::read_to_string("/proc/locks").ok())
    }
    #[cfg(not(target_os = "linux"))]
    {
        identify_holder_with(path, None)
    }
}

/// How many times [`identify_holder`] reads `/proc/locks` before it gives up on the table. The
/// kernel serves that file a page per `read` and starts each page by entry index, so when other
/// locks on the host are released between two pages, one read can skip a lock held the whole time.
/// A read that finds no confirmed holder is therefore taken again; a holder that is really not
/// visible from here costs only these few reads, on the refusal path.
#[cfg(target_os = "linux")]
const PROC_LOCKS_READS: usize = 4;

/// [`identify_holder`] with the `/proc/locks` reader passed in, so tests can hand it a table that
/// skipped the holder's row. An unreadable table is not read again.
#[cfg(target_os = "linux")]
fn identify_holder_reading(
    path: &Path,
    mut read_table: impl FnMut() -> Option<String>,
) -> Option<u32> {
    for _ in 0..PROC_LOCKS_READS {
        let table = read_table();
        if let Some(pid) = identify_holder_with(path, table.as_deref()) {
            return Some(pid);
        }
        table.as_ref()?;
    }
    None
}

/// The live process holding the seller lock at `path`, confirmed as [`identify_holder`] does, for a
/// caller that inspects it (`maxplayer doctor`). Read-only; `None` when no holder is visible from here.
pub fn identify(path: impl AsRef<Path>) -> Option<u32> {
    identify_holder(path.as_ref())
}

/// [`identify_holder`] with the kernel lock table passed in (`None`: not readable, or not Linux), so
/// tests can prove the recorded-pid branch on its own.
fn identify_holder_with(path: &Path, proc_locks: Option<&str>) -> Option<u32> {
    if let Ok(content) = std::fs::read_to_string(path)
        && let Some(pid) = content
            .strip_suffix('\n')
            .and_then(|pid| pid.trim().parse::<u32>().ok())
        && pid > 0
        && holds_file_open(pid, path).unwrap_or(false)
    {
        return Some(pid);
    }
    #[cfg(target_os = "linux")]
    {
        flock_holder_from_proc_locks(proc_locks?, path)
            .into_iter()
            .find(|pid| holds_file_open(*pid, path).unwrap_or(false))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = proc_locks;
        None
    }
}

/// The pids of FLOCK entries in a `/proc/locks` table that lock the file at `path` (matched by
/// device and inode). Entries marked `->` are waiters, not holders, and are skipped.
#[cfg(target_os = "linux")]
fn flock_holder_from_proc_locks(table: &str, path: &Path) -> Vec<u32> {
    use std::os::unix::fs::MetadataExt;
    let Ok(meta) = std::fs::metadata(path) else {
        return Vec::new();
    };
    let (major, minor, inode) = (libc::major(meta.dev()), libc::minor(meta.dev()), meta.ino());
    table
        .lines()
        .filter_map(|line| {
            // "1: FLOCK  ADVISORY  WRITE 4242 fd:01:123456 0 EOF"
            let fields: Vec<&str> = line.split_whitespace().collect();
            if fields.get(1) != Some(&"FLOCK") {
                return None;
            }
            let pid = fields.get(4)?.parse::<u32>().ok().filter(|pid| *pid > 0)?;
            let mut location = fields.get(5)?.split(':');
            let dev_major = u32::from_str_radix(location.next()?, 16).ok()?;
            let dev_minor = u32::from_str_radix(location.next()?, 16).ok()?;
            let ino = location.next()?.parse::<u64>().ok()?;
            (dev_major == major && dev_minor == minor && ino == inode).then_some(pid)
        })
        .collect()
}

/// #1299: who holds a seller home lock, as seen by another process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockHolder {
    /// No lock file, or nothing holds it: no seller node is running on this home.
    Free,
    /// A process holds it and recorded this pid.
    Pid(u32),
    /// Held, but no pid recorded: a seller from before #1299 (which does not handle SIGUSR1 either),
    /// or one still booting (the pid is recorded only once its SIGUSR1 handler is installed).
    Unrecorded,
}

/// #1299: probe a seller home lock without taking it for longer than the probe.
///
/// Opens the file read-only (never creates it) and tries a NON-blocking shared lock: success means
/// nobody holds it (released again at once); `EWOULDBLOCK` means a node holds it, and the file's
/// content is the pid that node recorded. The brief shared lock can make a node starting in that
/// same instant fail its own acquire, which it reports as an ordinary "already owned" refusal.
pub fn holder(path: impl AsRef<Path>) -> Result<LockHolder, LockError> {
    use std::io::Read;
    let mut file = match OpenOptions::new().read(true).open(path.as_ref()) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(LockHolder::Free),
        Err(error) => return Err(LockError::Open(error.to_string())),
    };
    // Safety: plain libc call on a valid descriptor owned by `file` for the whole call.
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) };
    if rc == 0 {
        // Unlock explicitly, as `HomeLock`'s drop does: a child another thread is spawning may
        // hold a copy of this descriptor, and the close alone would leave our shared lock in place.
        // Safety: plain libc call on a valid descriptor owned by `file`.
        unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
        return Ok(LockHolder::Free);
    }
    let error = std::io::Error::last_os_error();
    if error.raw_os_error() != Some(libc::EWOULDBLOCK) {
        return Err(LockError::Flock(error.to_string()));
    }
    let mut content = String::new();
    file.read_to_string(&mut content)
        .map_err(|error| LockError::Open(error.to_string()))?;
    // #1299: `record_pid` truncates, then writes `<pid>\n`. Only a newline-terminated read is a
    // complete pid: a probe landing between the two steps (or mid-write) reads a prefix, which must
    // not be signalled. Off Linux nothing else checks the pid, so this is the only guard there.
    let Some(pid) = content.strip_suffix('\n') else {
        return Ok(LockHolder::Unrecorded);
    };
    Ok(match pid.trim().parse::<u32>() {
        Ok(pid) if pid > 0 => LockHolder::Pid(pid),
        _ => LockHolder::Unrecorded,
    })
}

/// #1299: why a drain request was not sent.
#[derive(Debug)]
pub enum DrainRefusal {
    /// Nothing holds the lock: no seller is running on this home.
    NotRunning,
    /// Held, but no pid recorded.
    Unrecorded,
    /// The recorded pid does not have this lock file open: the node runs in another pid namespace
    /// (a container) or the pid is not the holder. Signalling it could hit an unrelated process.
    NotHolder { pid: u32 },
    /// The lock or the holder could not be inspected.
    Inspect(String),
    /// `kill(2)` failed.
    Signal { pid: u32, error: String },
}

impl std::fmt::Display for DrainRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotRunning => write!(f, "no seller is running on this home (its lock is free)"),
            Self::Unrecorded => write!(
                f,
                "a seller holds this home but recorded no pid, so nothing was sent: it is still \
                 booting (retry in a moment) or older than the drain feature (SIGUSR1 would kill \
                 it outright — wait until it is idle and stop it normally)"
            ),
            Self::NotHolder { pid } => write!(
                f,
                "the recorded seller pid {pid} cannot be confirmed as this home's lock holder from \
                 here, so nothing was sent: the seller probably runs in a container (use `docker \
                 exec <container> maxplayer seller drain` or `docker kill --signal=USR1 \
                 <container>`) or as another OS user (run `seller drain` as that user)"
            ),
            Self::Inspect(error) => write!(f, "could not inspect the running seller: {error}"),
            Self::Signal { pid, error } => write!(f, "could not signal seller pid {pid}: {error}"),
        }
    }
}

impl std::error::Error for DrainRefusal {}

/// #1299: ask the seller node holding the lock at `path` to drain (SIGUSR1). Returns its pid.
///
/// Signals only a pid that (on Linux) is proven to have THIS lock file open, so a recorded pid that
/// means something else here — a container's pid namespace, a reused pid — is refused, not hit.
pub fn request_drain(path: impl AsRef<Path>) -> Result<u32, DrainRefusal> {
    let path = path.as_ref();
    let pid = match holder(path).map_err(|error| DrainRefusal::Inspect(error.to_string()))? {
        LockHolder::Free => return Err(DrainRefusal::NotRunning),
        LockHolder::Unrecorded => return Err(DrainRefusal::Unrecorded),
        LockHolder::Pid(pid) => pid,
    };
    if !holds_file_open(pid, path).map_err(DrainRefusal::Inspect)? {
        return Err(DrainRefusal::NotHolder { pid });
    }
    let raw = libc::pid_t::try_from(pid).map_err(|_| DrainRefusal::NotHolder { pid })?;
    // Safety: plain libc call; `raw` is a positive pid verified above.
    if unsafe { libc::kill(raw, libc::SIGUSR1) } != 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ESRCH) {
            return Err(DrainRefusal::NotRunning); // exited between the check and the signal
        }
        return Err(DrainRefusal::Signal { pid, error: error.to_string() });
    }
    Ok(pid)
}

/// #1299: whether the node a drain was sent to is still up, for a caller waiting on the drain.
///
/// Read-only on purpose: it never touches the lock, so polling it cannot make a supervisor's
/// immediate restart of the drained node fail its own acquire. On Linux "up" means the pid still has
/// the lock file open (a reused pid does not); elsewhere, that the pid still exists.
pub fn still_holding(pid: u32, path: impl AsRef<Path>) -> bool {
    #[cfg(target_os = "linux")]
    {
        holds_file_open(pid, path.as_ref()).unwrap_or(false)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = path;
        let Ok(raw) = libc::pid_t::try_from(pid) else {
            return false;
        };
        // Safety: signal 0 only probes for existence.
        unsafe { libc::kill(raw, 0) == 0 }
    }
}

/// Whether `pid` has the file at `path` open, compared by device and inode through `/proc`.
#[cfg(target_os = "linux")]
fn holds_file_open(pid: u32, path: &Path) -> Result<bool, String> {
    use std::os::unix::fs::MetadataExt;
    let lock = std::fs::metadata(path).map_err(|error| format!("{}: {error}", path.display()))?;
    let fds = std::path::PathBuf::from(format!("/proc/{pid}/fd"));
    let entries = match std::fs::read_dir(&fds) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        // Not ours to inspect: another user's process, or a host pid such as 1/2 that a container's
        // seller wrote from inside its own pid namespace. Unconfirmed means not signalled.
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => return Ok(false),
        Err(error) => return Err(format!("{}: {error}", fds.display())),
    };
    Ok(entries.flatten().any(|entry| {
        std::fs::metadata(entry.path())
            .is_ok_and(|open| open.dev() == lock.dev() && open.ino() == lock.ino())
    }))
}

/// Elsewhere there is no `/proc`: the held lock plus a pid its holder wrote that is alive and ours
/// to signal is the evidence. A dead pid (ESRCH) or one we may not signal (EPERM: another user, or
/// a pid such as 1 a container wrote) is not named.
#[cfg(not(target_os = "linux"))]
fn holds_file_open(pid: u32, _path: &Path) -> Result<bool, String> {
    // Safety: signal 0 only checks existence and permission; nothing is delivered.
    Ok(libc::pid_t::try_from(pid).is_ok_and(|raw| unsafe { libc::kill(raw, 0) } == 0))
}

/// The command that names a lock file's holder: `fuser -v` on Linux; macOS's BSD `fuser` has no
/// `-v`, so `lsof` there.
#[cfg(target_os = "linux")]
const FIND_HOLDER: &str = "fuser -v";
#[cfg(not(target_os = "linux"))]
const FIND_HOLDER: &str = "lsof";

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    fn temp_lock(label: &str) -> PathBuf {
        let id = NEXT.fetch_add(1, Ordering::SeqCst);
        std::env::temp_dir().join(format!(
            "maxplayer-seller-lock-{label}-{}-{id}.lock",
            std::process::id()
        ))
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

    /// A refused start names the live holder and how to stop it, also when the holder recorded no
    /// pid (a node still booting, or one older than #1299, as after an upgrade): the kernel's lock
    /// table names it. RED ON REVERT: make `identify_holder` return `None` and the pid is missing.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_refused_start_names_the_holding_pid_and_how_to_stop_it() {
        let path = temp_lock("names-holder");
        let _ = std::fs::remove_file(&path);
        let me = std::process::id();

        // Held, no pid recorded: found through /proc/locks.
        let held = HomeLock::acquire(&path).expect("first acquire");
        let refused = HomeLock::acquire(&path).expect_err("second acquire must be refused");
        assert!(
            matches!(refused, LockError::Held { holder: Some(pid), .. } if pid == me),
            "{refused:?}"
        );
        let message = refused.to_string();
        assert!(
            message.starts_with("another maxplayer seller already owns this home (lock held: "),
            "the existing line shape is kept: {message}"
        );
        assert!(message.contains(&format!("held by pid {me}")), "{message}");
        assert!(message.contains(&format!("`kill {me}`")), "{message}");
        let home = path.parent().unwrap().display().to_string();
        assert!(
            message.contains(&format!("`maxplayer seller drain --home {home}`")),
            "{message}"
        );

        // Held, pid recorded: the recorded pid is used.
        held.record_pid().expect("record");
        let refused = HomeLock::acquire(&path).expect_err("still held");
        assert!(
            matches!(refused, LockError::Held { holder: Some(pid), .. } if pid == me),
            "{refused:?}"
        );

        drop(held);
        HomeLock::acquire(&path).expect("free again once the holder releases it");
        let _ = std::fs::remove_file(&path);
    }

    /// The lock-table parser matches only FLOCK holders of this exact file.
    #[cfg(target_os = "linux")]
    #[test]
    fn proc_locks_parsing_matches_only_flock_holders_of_this_file() {
        use std::os::unix::fs::MetadataExt;
        let path = temp_lock("proc-locks");
        std::fs::write(&path, "").unwrap();
        let meta = std::fs::metadata(&path).unwrap();
        let (major, minor) = (libc::major(meta.dev()), libc::minor(meta.dev()));
        let here = format!("{major:02x}:{minor:02x}:{}", meta.ino());
        let other = format!("{major:02x}:{minor:02x}:{}", meta.ino() + 1);
        let table = format!(
            "1: POSIX  ADVISORY  WRITE 11 {here} 0 EOF\n\
             2: FLOCK  ADVISORY  WRITE 22 {other} 0 EOF\n\
             3: FLOCK  ADVISORY  WRITE 33 {here} 0 EOF\n\
             3: -> FLOCK  ADVISORY  WRITE 44 {here} 0 EOF\n"
        );
        assert_eq!(flock_holder_from_proc_locks(&table, &path), vec![33]);
        let _ = std::fs::remove_file(&path);
    }

    /// dot-bot review of #1431: where the holder's pid cannot be proven (no `/proc`), the refusal
    /// names the recorded pid as unconfirmed, says how to check it, and never suggests `kill`.
    /// RED ON REVERT: format an unconfirmed pid like a confirmed one and `kill 4242` appears.
    #[test]
    fn an_unconfirmed_pid_gets_a_check_and_no_kill_hint() {
        let path = Path::new("/h/seller.lock");
        let unconfirmed = held_message(path, Some(4242), false);
        assert!(!unconfirmed.contains("kill"), "{unconfirmed}");
        assert!(unconfirmed.contains("recorded pid 4242"), "{unconfirmed}");
        assert!(unconfirmed.contains("cannot confirm"), "{unconfirmed}");
        assert!(unconfirmed.contains(&format!("`{FIND_HOLDER} /h/seller.lock`")), "{unconfirmed}");
        assert!(unconfirmed.contains("`maxplayer seller drain --home /h`"), "{unconfirmed}");
        // advisor r2 of #1431: `seller drain` signals the recorded pid, so it is offered only for
        // the case where the inspector shows that pid, and the reader is told not to run it
        // otherwise. RED ON REVERT: the old "then stop that seller with drain" wording.
        assert!(unconfirmed.contains("If it lists pid 4242, stop that seller with"), "{unconfirmed}");
        assert!(unconfirmed.contains("do not run `seller drain`, which signals pid 4242"), "{unconfirmed}");
        assert!(unconfirmed.contains("until their deadlines"), "{unconfirmed}");
        let confirmed = held_message(path, Some(4242), true);
        assert!(confirmed.contains("`kill 4242`"), "{confirmed}");
        assert!(confirmed.contains("until their deadlines"), "{confirmed}");
    }

    /// advisor r2 of #1431: the refusal a user actually sees (`LockError::Held`'s Display, which
    /// applies [`HOLDER_CONFIRMED`]) suggests `kill` only on Linux, and names the platform's real
    /// inspector by its literal command. RED ON REVERT: `HOLDER_CONFIRMED = true` off Linux, or
    /// `FIND_HOLDER = "fuser -v"` on macOS (BSD fuser has no `-v`).
    #[test]
    fn the_shown_refusal_matches_the_platform() {
        let shown = LockError::Held {
            path: PathBuf::from("/h/seller.lock"),
            holder: Some(4242),
        }
        .to_string();
        #[cfg(target_os = "linux")]
        {
            assert!(shown.contains("`kill 4242`"), "{shown}");
            let none = held_message(Path::new("/h/seller.lock"), None, true);
            assert!(none.contains("`fuser -v /h/seller.lock`"), "{none}");
            assert!(none.contains("(another OS user or a container)"), "{none}");
        }
        #[cfg(not(target_os = "linux"))]
        {
            assert!(!shown.contains("kill"), "{shown}");
            assert!(shown.contains("`lsof /h/seller.lock`"), "{shown}");
            let none = held_message(Path::new("/h/seller.lock"), None, false);
            assert!(none.contains("has not recorded its pid yet"), "{none}");
        }
    }

    /// advisor r2 of #1431: off Linux the only evidence is that the recorded pid is alive and ours
    /// to signal. RED ON REVERT: return `Ok(true)` unconditionally and the dead pid is named.
    #[cfg(not(target_os = "linux"))]
    #[test]
    fn off_linux_a_holder_pid_must_be_alive_and_ours() {
        let path = Path::new("/nonexistent/seller.lock");
        assert_eq!(holds_file_open(std::process::id(), path), Ok(true));
        assert_eq!(holds_file_open(u32::MAX, path), Ok(false), "does not fit a pid_t");
        let mut child = std::process::Command::new("true").spawn().expect("spawn");
        let dead = child.id();
        child.wait().expect("reap");
        assert_eq!(holds_file_open(dead, path), Ok(false), "an exited, reaped pid");
    }

    /// advisor r2 of #1431: the recorded pid alone identifies the holder, with no kernel lock table
    /// to fall back on (a Linux host without a readable `/proc/locks`, or any other platform).
    /// RED ON REVERT: delete the recorded-pid branch of `identify_holder_with` and this is `None`;
    /// on Linux the table-only path is proven to stay independent by passing `None` here.
    #[test]
    fn the_recorded_pid_alone_names_the_holder() {
        let path = temp_lock("recorded-only");
        let held = HomeLock::acquire(&path).expect("first acquire");
        assert_eq!(identify_holder_with(&path, None), None, "nothing recorded yet");
        held.record_pid().expect("record");
        assert_eq!(identify_holder_with(&path, None), Some(std::process::id()));
        drop(held);
        let _ = std::fs::remove_file(&path);
    }

    /// A `/proc/locks` read that skipped the holder's row (the kernel pages the table by entry
    /// index, so rows released elsewhere between two pages shift the rest past the reader) is read
    /// again rather than reported as "no holder". RED ON REVERT: set `PROC_LOCKS_READS` to 1 and
    /// the first, row-less table ends the search with `None`.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_lock_table_read_that_skipped_the_holder_is_read_again() {
        use std::os::unix::fs::MetadataExt;
        let path = temp_lock("skipped-row");
        let _ = std::fs::remove_file(&path);
        let held = HomeLock::acquire(&path).expect("acquire"); // no pid recorded: table only
        // Fixed tables, not live reads: a live /proc/locks read can itself skip our row under the
        // parallel lock churn this guards against. The row is real (our pid, this file's device
        // and inode), so parsing and the `/proc/<pid>/fd` confirmation still run for real.
        let meta = std::fs::metadata(&path).expect("stat");
        let our_row = format!(
            "1: FLOCK  ADVISORY  WRITE {} {:02x}:{:02x}:{} 0 EOF",
            std::process::id(),
            libc::major(meta.dev()),
            libc::minor(meta.dev()),
            meta.ino()
        );
        let other_row = "2: POSIX  ADVISORY  WRITE 4242 fd:01:1 0 EOF".to_string();

        let mut reads = 0;
        let found = identify_holder_reading(&path, || {
            reads += 1;
            Some(if reads == 1 { other_row.clone() } else { format!("{other_row}\n{our_row}") })
        });
        assert_eq!(found, Some(std::process::id()), "the second read finds the holder");
        assert_eq!(reads, 2, "stops at the first read that names the holder");

        // Bounded: a table that never lists the holder is read PROC_LOCKS_READS times, then None.
        let mut reads = 0;
        let missing = identify_holder_reading(&path, || {
            reads += 1;
            Some(other_row.clone())
        });
        assert_eq!((missing, reads), (None, PROC_LOCKS_READS));

        // An unreadable table is not read again.
        let mut reads = 0;
        let unreadable = identify_holder_reading(&path, || {
            reads += 1;
            None
        });
        assert_eq!((unreadable, reads), (None, 1));

        drop(held);
        let _ = std::fs::remove_file(&path);
    }

    /// Dropping the lock frees it at once even while another copy of its descriptor is open, as in
    /// a child another thread is spawning (it holds copies until it execs). RED ON REVERT: drop
    /// the `LOCK_UN` in `Drop` and the copy keeps the lock.
    #[test]
    fn a_dropped_lock_is_free_while_a_spawning_child_still_holds_a_copy() {
        let path = temp_lock("inherited-copy");
        let _ = std::fs::remove_file(&path);
        let held = HomeLock::acquire(&path).expect("acquire");
        // Safety: dup of a valid descriptor. The copy shares the open file description, as a
        // spawned child's inherited copy does.
        let copy = unsafe { libc::dup(held._file.as_raw_fd()) };
        assert!(copy >= 0, "dup");
        drop(held);
        assert_eq!(holder(&path).unwrap(), LockHolder::Free, "free while the copy is open");
        let again = HomeLock::acquire(&path).expect("a starter takes it while the copy is open");
        drop(again);
        // Safety: closes the descriptor this test dup'd above.
        unsafe { libc::close(copy) };
        let _ = std::fs::remove_file(&path);
    }

    /// dot-bot review of #1431: a home path with a space or a quote is shell-quoted in the copied
    /// commands, so pasting them works. RED ON REVERT: print `home.display()` raw.
    #[test]
    fn copied_commands_quote_a_home_with_spaces() {
        let message = held_message(Path::new("/srv/my seats/bob's/seller.lock"), None, true);
        assert!(
            message.contains("`maxplayer seller drain --home '/srv/my seats/bob'\\''s'`"),
            "{message}"
        );
        assert!(
            message.contains(&format!("`{FIND_HOLDER} '/srv/my seats/bob'\\''s/seller.lock'`")),
            "{message}"
        );
        assert_eq!(shell_word("/home/a-b/.mp_1"), "/home/a-b/.mp_1");
    }

    /// An unidentified holder still gets a next step rather than a bare refusal.
    #[test]
    fn an_unidentified_holder_still_gets_a_next_step() {
        let message = LockError::Held {
            path: PathBuf::from("/h/seller.lock"),
            holder: None,
        }
        .to_string();
        assert!(message.contains("could not be identified"), "{message}");
        #[cfg(target_os = "linux")]
        assert!(message.contains("`fuser -v /h/seller.lock`"), "{message}");
        #[cfg(not(target_os = "linux"))]
        assert!(message.contains("`lsof /h/seller.lock`"), "{message}");
        assert!(
            message.contains("`maxplayer seller drain --home /h`"),
            "{message}"
        );
    }

    /// #1299: taking the lock records NO pid (a booting node must not be signalled); the pid appears
    /// only on `record_pid`, a probe reads it without disturbing the lock, a stale pid from a
    /// previous holder is cleared on acquire, and a released lock is free with its pid cleared.
    /// RED ON REVERT: write the pid in `acquire` and the first assertion after it fails.
    #[test]
    fn the_holder_records_its_pid_and_a_probe_reads_it() {
        let path = temp_lock("holder");
        let _ = std::fs::remove_file(&path);
        assert_eq!(holder(&path).unwrap(), LockHolder::Free, "no file: free");
        std::fs::write(&path, "999999\n").unwrap(); // a crashed holder's leftover
        let held = HomeLock::acquire(&path).expect("acquire");
        assert_eq!(holder(&path).unwrap(), LockHolder::Unrecorded, "booting: no pid yet");
        assert!(
            matches!(request_drain(&path), Err(DrainRefusal::Unrecorded)),
            "a booting node is never signalled"
        );
        held.record_pid().expect("record");
        assert_eq!(holder(&path).unwrap(), LockHolder::Pid(std::process::id()));
        assert_eq!(holder(&path).unwrap(), LockHolder::Pid(std::process::id()), "probing twice");
        // #1299 N6: a partial write (no trailing newline yet) is not a pid.
        // RED ON REVERT: parse the content without requiring the newline and this reads `Pid(..)`.
        std::fs::write(&path, std::process::id().to_string().get(..1).unwrap()).unwrap();
        assert_eq!(holder(&path).unwrap(), LockHolder::Unrecorded, "a mid-write prefix is not a pid");
        held.record_pid().expect("record again");
        assert_eq!(holder(&path).unwrap(), LockHolder::Pid(std::process::id()));
        drop(held);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "", "the pid is cleared on release");
        assert_eq!(holder(&path).unwrap(), LockHolder::Free, "released: free");
        // A pid file left behind is not a holder.
        assert!(matches!(request_drain(&path), Err(DrainRefusal::NotRunning)));
        let _ = std::fs::remove_file(&path);
    }

    /// #1299: a recorded pid that does not have the lock open (another pid namespace, a reused
    /// pid) is refused, never signalled. RED ON REVERT: drop the `/proc` check and the `sleep`
    /// child below is sent SIGUSR1, which kills it.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_recorded_pid_that_does_not_hold_the_lock_is_not_signalled() {
        let path = temp_lock("not-holder");
        let _ = std::fs::remove_file(&path);
        let mut stranger = std::process::Command::new("sleep").arg("30").spawn().expect("sleep");
        let held = HomeLock::acquire(&path).expect("acquire");
        std::fs::write(&path, format!("{}\n", stranger.id())).unwrap();
        let refused = request_drain(&path);
        assert!(
            matches!(refused, Err(DrainRefusal::NotHolder { pid }) if pid == stranger.id()),
            "{refused:?}"
        );
        assert!(stranger.try_wait().unwrap().is_none(), "the stranger must not have been signalled");
        let _ = stranger.kill();
        let _ = stranger.wait();
        drop(held);
        let _ = std::fs::remove_file(&path);
    }

    /// #1299 advisor r1: a container seller records its namespace pid (1 or 2 under tini), which on
    /// the host is init/kthreadd, whose `/proc/<pid>/fd` an ordinary user cannot read. That is "not
    /// confirmed" (refused, with the container hint), not an inspection error.
    /// RED ON REVERT: drop the `PermissionDenied` arm and a non-root run gets `Inspect`.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_host_pid_from_a_container_namespace_is_refused_not_an_error() {
        let path = temp_lock("container-pid");
        let _ = std::fs::remove_file(&path);
        let held = HomeLock::acquire(&path).expect("acquire");
        std::fs::write(&path, "1\n").unwrap();
        let refused = request_drain(&path);
        assert!(matches!(refused, Err(DrainRefusal::NotHolder { pid: 1 })), "{refused:?}");
        drop(held);
        let _ = std::fs::remove_file(&path);
    }

    /// #1299 advisor r1: a `seller drain` probe landing while a node starts must not make the node
    /// refuse its own home. RED ON REVERT: drop the retry in `acquire` and it reports `Held`.
    #[test]
    fn a_probe_holding_the_shared_lock_briefly_does_not_refuse_a_starter() {
        // The probe is released 3 ms after the starter begins, inside its ~8 ms retry window. On a
        // loaded host the releasing thread can wake later than that, so a `Held` refusal is tried
        // again with a fresh lock (up to three times); any other error fails at once. Without the
        // retry in `acquire` every attempt is refused: its first try lands while the probe holds.
        let mut last = None;
        for _ in 0..3 {
            let path = temp_lock("probe-race");
            let _ = std::fs::remove_file(&path);
            std::fs::write(&path, "").unwrap();
            let probe = OpenOptions::new().read(true).open(&path).unwrap();
            // Safety: plain libc call on a valid descriptor.
            assert_eq!(unsafe { libc::flock(probe.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) }, 0);
            let ready = std::sync::Arc::new(std::sync::Barrier::new(2));
            let release = std::thread::spawn({
                let ready = ready.clone();
                move || {
                    ready.wait();
                    std::thread::sleep(std::time::Duration::from_millis(3));
                    // Released as `holder` releases its probe: explicitly, so a copy of the
                    // descriptor in a child another test is spawning cannot keep it.
                    // Safety: plain libc call on a valid descriptor.
                    unsafe { libc::flock(probe.as_raw_fd(), libc::LOCK_UN) };
                    drop(probe);
                }
            });
            ready.wait();
            let attempt = HomeLock::acquire(&path);
            release.join().unwrap();
            let _ = std::fs::remove_file(&path);
            match attempt {
                Ok(held) => {
                    drop(held);
                    return;
                }
                Err(refused @ LockError::Held { .. }) => last = Some(refused),
                Err(other) => panic!("a momentary probe is not an owner: {other:?}"),
            }
        }
        panic!("a momentary probe is not an owner: refused three times, last {last:?}");
    }

    const DRAIN_CHILD_ENV: &str = "MAXPLAYER_TEST_DRAIN_CHILD_LOCK";

    /// Not a test on its own: the child half of the next test, re-executed in a separate process.
    /// Without the env var it returns at once.
    #[test]
    fn drain_child_process() {
        let Some(path) = std::env::var_os(DRAIN_CHILD_ENV) else {
            return;
        };
        extern "C" fn on_usr1(_: libc::c_int) {
            // Safety: `_exit` is async-signal-safe.
            unsafe { libc::_exit(0) }
        }
        // The node's order: lock, handler, THEN record the pid: the parent can only find us once a
        // signal can no longer kill us by default.
        let held = HomeLock::acquire(PathBuf::from(path)).expect("child acquire");
        let handler: extern "C" fn(libc::c_int) = on_usr1;
        // Safety: installs a handler that only calls an async-signal-safe function.
        unsafe { libc::signal(libc::SIGUSR1, handler as libc::sighandler_t) };
        held.record_pid().expect("child record");
        std::thread::sleep(std::time::Duration::from_secs(30));
        std::process::exit(7); // never signalled
    }

    /// A refused starter whose own pid is the one recorded in the lock file (two containers' PID 1
    /// sharing a home) must name the real holder, not itself: its own descriptor on the lock file is
    /// closed before the holder is identified. RED ON REVERT: drop the `drop(file)` in `acquire` and
    /// the parent names its own pid.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_starter_whose_pid_is_recorded_does_not_name_itself() {
        let path = temp_lock("self-pid");
        let _ = std::fs::remove_file(&path);
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "seller_node::lock::tests::drain_child_process", "--test-threads=1"])
            .env(DRAIN_CHILD_ENV, &path)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn child");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while holder(&path).unwrap() != LockHolder::Pid(child.id()) {
            assert!(child.try_wait().unwrap().is_none(), "the child exited early");
            assert!(std::time::Instant::now() < deadline, "the child never took the lock");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let me = std::process::id();
        std::fs::write(&path, format!("{me}\n")).expect("record our own pid");
        let refused = HomeLock::acquire(&path).expect_err("the child holds it");
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_file(&path);
        assert!(
            matches!(refused, LockError::Held { holder: Some(pid), .. } if pid == child.id()),
            "must name the child {}, not ourselves {me}: {refused:?}",
            child.id()
        );
    }

    /// #1299: `request_drain` finds the real holder in another process through the lock alone and
    /// delivers SIGUSR1 to it.
    #[cfg(target_os = "linux")]
    #[test]
    fn request_drain_signals_the_process_holding_the_lock() {
        let path = temp_lock("drain-child");
        let _ = std::fs::remove_file(&path);
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "seller_node::lock::tests::drain_child_process", "--test-threads=1"])
            .env(DRAIN_CHILD_ENV, &path)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn child");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while holder(&path).unwrap() != LockHolder::Pid(child.id()) {
            if let Some(status) = child.try_wait().unwrap() {
                let mut stderr = String::new();
                let _ = std::io::Read::read_to_string(&mut child.stderr.take().unwrap(), &mut stderr);
                panic!("the child exited early ({status}): {stderr}");
            }
            assert!(std::time::Instant::now() < deadline, "the child never took the lock");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(request_drain(&path).expect("drain sent"), child.id());
        let status = child.wait().unwrap();
        assert!(!still_holding(child.id(), &path), "an exited holder is not still holding");
        assert_eq!(status.code(), Some(0), "the child must exit through its SIGUSR1 handler");
        assert_eq!(holder(&path).unwrap(), LockHolder::Free);
        let _ = std::fs::remove_file(&path);
    }
}
