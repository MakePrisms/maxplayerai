//! Operator console output — the stderr an operator actually watches.
//!
//! Every operator-facing line carries a `YYYY-MM-DDTHH:MM:SSZ` UTC stamp, because an unstamped stream
//! cannot answer the two questions an operator asks of it: *did anything happen since I last looked*,
//! and *does this line line up with that relay event*. Before this the seller printed bare lines and
//! neither question was answerable from the log alone (#489). The date is part of the stamp because
//! a daemon's log spans days: a time of day alone cannot place a line from yesterday next to a
//! message sent yesterday.
//!
//! This is the console channel. It is NOT [`crate::log`] (the durable event envelope log), NOT
//! [`crate::telemetry`] (the episode/brain stream), and NOT [`crate::announce`] (lifecycle signals).
//! Nothing here is money-path; it is what a human reads.
//!
//! # The memory tail
//!
//! A seller daemon with automatic error reports on (docs/specs/maxplayer-report.md §12.3) keeps the
//! last [`BUFFER_LINES`] printed lines in memory ([`start_buffer`], [`buffered`]), so a report can
//! carry the lines around a failure. Only lines that were printed go in (a verbose line only when
//! verbose output is on), nothing is written to disk, and the lock is held only to push or copy:
//! never across an `await`, because the macros are synchronous.
//!
//! # The disk log
//!
//! A buyer daemon that an agent started has its stderr on `/dev/null`, so its lines were lost and a
//! bug report could not carry them. It keeps the printed lines in `<home>/`[`BUYER_LOG_FILE`]
//! ([`start_disk_log`]), owner-only and at most two files of [`DISK_LOG_MAX_BYTES`], which
//! `maxplayer report` reads (docs/specs/maxplayer-report.md §3).

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Env var that opts into the verbose console lines. Any non-empty value other than `0` enables.
pub const VERBOSE_ENV: &str = "MAXPLAYER_VERBOSE";

/// Width of [`stamp`]: `YYYY-MM-DDTHH:MM:SSZ`.
pub const STAMP_LEN: usize = 20;

/// `YYYY-MM-DDTHH:MM:SSZ` in UTC. Falls back to `----------T--:--:--Z` (same width) if the clock is
/// before the Unix epoch, so a broken clock degrades one field instead of panicking a daemon.
pub fn stamp() -> String {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(since) => format_unix(since.as_secs()),
        Err(_) => "----------T--:--:--Z".to_owned(),
    }
}

/// Render unix seconds as `YYYY-MM-DDTHH:MM:SSZ`.
///
/// Split from [`stamp`] so the formatting is testable at chosen times. Asserting the width of a
/// live clock reading cannot prove zero-padding: at 15:42:33 an unpadded formatter produces the
/// full width too, so that check passes for most of the day no matter what the code does.
fn format_unix(unix: u64) -> String {
    let (year, month, day) = civil_from_days(unix / 86_400);
    let seconds_of_day = unix % 86_400;
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        seconds_of_day / 3600,
        (seconds_of_day % 3600) / 60,
        seconds_of_day % 60
    )
}

/// Days since 1970-01-01 to a proleptic Gregorian (year, month, day), after Howard Hinnant's
/// `civil_from_days`. Unsigned throughout: a stamp is never before the epoch (see [`stamp`]).
fn civil_from_days(days: u64) -> (u64, u64, u64) {
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z - era * 146_097; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11], March-based
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    (year, month, day)
}

/// Split a stamped line into its stamp and the message after it, or `None` when the line does not
/// start with a stamp of [`stamp`]'s shape. For tests and log readers that check what follows it.
pub fn split_stamp(line: &str) -> Option<(&str, &str)> {
    let (stamp, rest) = line.split_once(' ')?;
    let shaped = stamp.len() == STAMP_LEN
        && stamp.ends_with('Z')
        && stamp
            .bytes()
            .enumerate()
            .all(|(i, b)| match i {
                4 | 7 => b == b'-',
                10 => b == b'T',
                13 | 16 => b == b':',
                19 => b == b'Z',
                _ => b.is_ascii_digit() || b == b'-',
            });
    shaped.then_some((stamp, rest))
}

/// `line` with the current [`stamp`] in front: for a line built as a string (a start line).
pub fn stamped(line: &str) -> String {
    format!("{} {line}", stamp())
}

/// Whether verbose console lines are enabled.
///
/// Read fresh each call rather than cached: a daemon started without it should be able to have the
/// variable set and be restarted, and a cached read makes the knob look broken in tests.
pub fn verbose_enabled() -> bool {
    verbose_from(std::env::var(VERBOSE_ENV).ok().as_deref())
}

/// The knob's decision, split from the env read so it is testable without mutating process-global
/// state. Off unless explicitly set: a verbose default would defeat the point of the noise pass.
fn verbose_from(value: Option<&str>) -> bool {
    match value {
        Some(value) => {
            let value = value.trim();
            !value.is_empty() && value != "0"
        }
        None => false,
    }
}

/// Compose one console line: the stamp, a space, then the message.
///
/// The macros below print exactly this. Keeping composition in a function rather than inside the
/// macro is what makes the rendered line assertable in a test — a macro that formats straight to
/// stderr can only be eyeballed.
pub fn line(message: std::fmt::Arguments<'_>) -> String {
    format!("{} {message}", stamp())
}

/// How many printed lines the memory tail keeps (spec §12.3).
pub const BUFFER_LINES: usize = 500;
/// A longer line is cut to this many bytes in the memory tail (the printed line is untouched), so
/// the tail stays bounded. A report cuts its lines much shorter, after redaction.
const BUFFER_LINE_MAX_BYTES: usize = 8 * 1024;

/// The last `cap` lines, each with a sequence number that only grows, so a reader can name "every
/// line up to here" ([`Self::mark`]) and still find them after newer lines arrived.
#[derive(Debug)]
pub struct LineBuffer {
    cap: usize,
    next: u64,
    lines: VecDeque<(u64, String)>,
}

impl LineBuffer {
    pub const fn new(cap: usize) -> Self {
        Self {
            cap,
            next: 1,
            lines: VecDeque::new(),
        }
    }

    /// Keep `line` (cut to [`BUFFER_LINE_MAX_BYTES`]), dropping the oldest past the cap. Returns its
    /// sequence number.
    pub fn push(&mut self, line: &str) -> u64 {
        let seq = self.next;
        self.next += 1;
        if self.cap == 0 {
            return seq;
        }
        while self.lines.len() >= self.cap {
            self.lines.pop_front();
        }
        self.lines
            .push_back((seq, cut_at_boundary(line, BUFFER_LINE_MAX_BYTES)));
        seq
    }

    /// The sequence number of the newest line pushed so far (0 before the first).
    pub fn mark(&self) -> u64 {
        self.next - 1
    }

    /// Every kept line, oldest first.
    pub fn snapshot(&self) -> Vec<(u64, String)> {
        self.lines.iter().cloned().collect()
    }
}

fn cut_at_boundary(line: &str, max_bytes: usize) -> String {
    if line.len() <= max_bytes {
        return line.to_owned();
    }
    let mut end = max_bytes;
    while !line.is_char_boundary(end) {
        end -= 1;
    }
    line[..end].to_owned()
}

static BUFFER_ON: AtomicBool = AtomicBool::new(false);
static BUFFER: Mutex<LineBuffer> = Mutex::new(LineBuffer::new(BUFFER_LINES));

/// Start keeping printed lines in memory (the seller daemon does, when automatic error reports are
/// on). Off by default, so every other process pays nothing for it.
pub fn start_buffer() {
    BUFFER_ON.store(true, Ordering::Relaxed);
}

fn with_buffer<T>(f: impl FnOnce(&mut LineBuffer) -> T) -> T {
    // A poisoned lock still holds plain lines; keep using them.
    let mut buffer = BUFFER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    f(&mut buffer)
}

/// The memory tail, oldest first (empty unless [`start_buffer`] ran).
pub fn buffered() -> Vec<(u64, String)> {
    with_buffer(|buffer| buffer.snapshot())
}

/// The sequence number of the newest buffered line: a trigger records it, so its report can pick
/// the lines printed before it even when it is built later.
pub fn mark() -> u64 {
    with_buffer(|buffer| buffer.mark())
}

/// [`mark`] without waiting, for a panic hook: a panic raised while this thread holds the buffer
/// lock would deadlock on [`mark`]. When the lock is busy, `u64::MAX` (every buffered line).
pub fn mark_without_waiting() -> u64 {
    match BUFFER.try_lock() {
        Ok(buffer) => buffer.mark(),
        Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner().mark(),
        Err(std::sync::TryLockError::WouldBlock) => u64::MAX,
    }
}

/// The buyer daemon's log in its home. The older half is the same name with `.1` added.
pub const BUYER_LOG_FILE: &str = "buyer-daemon.log";
/// The log moves to `.1` (replacing the one before) when the next line would pass this size.
pub const DISK_LOG_MAX_BYTES: u64 = 1024 * 1024;

static DISK_ON: AtomicBool = AtomicBool::new(false);
static DISK: Mutex<Option<PathBuf>> = Mutex::new(None);

/// Also append every line this process prints to the file at `path` (see the module docs). Does
/// nothing when something other than a plain file is there (a link, a directory); a file left with a
/// wider mode becomes private again.
pub fn start_disk_log(path: PathBuf) {
    if let Ok(found) = std::fs::symlink_metadata(&path) {
        if !found.is_file() {
            return;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        }
    }
    *DISK.lock().unwrap_or_else(|p| p.into_inner()) = Some(path);
    DISK_ON.store(true, Ordering::Relaxed);
}

/// Write one line to the disk log only: for text this process prints itself, without the macros (a
/// start line, the error it exits with).
pub fn note_on_disk(message: std::fmt::Arguments<'_>) {
    if DISK_ON.load(Ordering::Relaxed)
        && let Some(path) = &*DISK.lock().unwrap_or_else(|p| p.into_inner())
    {
        let _ = append_line(path, &line(message), DISK_LOG_MAX_BYTES);
    }
}

/// [`note_on_disk`] for a panic hook: it never waits, because a panic raised while this thread holds
/// the lock would deadlock.
pub fn note_panic_on_disk(message: std::fmt::Arguments<'_>) {
    if let Ok(path) = DISK.try_lock()
        && let Some(path) = &*path
    {
        let _ = append_line(path, &line(message), DISK_LOG_MAX_BYTES);
    }
}

fn rotated(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".1");
    PathBuf::from(name)
}

/// Append `line` as one line. The file is opened per line, so a second daemon that fails at the home
/// lock can write its reason and rotate without leaving the first one writing to a moved file.
fn append_line(path: &Path, line: &str, max_bytes: u64) -> std::io::Result<()> {
    use std::io::Write;
    let mut text = cut_at_boundary(line, BUFFER_LINE_MAX_BYTES).replace(['\n', '\r'], " ");
    text.push('\n');
    let open = || {
        let mut options = std::fs::OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options.open(path)
    };
    let mut file = open()?;
    let len = file.metadata()?.len();
    let full = |len: u64| len > 0 && len + text.len() as u64 > max_bytes;
    // Only the process that holds the lock on the full file moves it, and only while that file is
    // still the one at `path`: a second mover would put the fresh file over the older half. Nobody
    // waits; the process that loses writes to whatever is at `path` now.
    if full(len) {
        if file.try_lock().is_ok()
            && std::fs::metadata(path).is_ok_and(|now| full(now.len()))
            && std::fs::rename(path, rotated(path)).is_err()
        {
            // It cannot be moved: start over in place, so the log keeps its limit.
            file.set_len(0)?;
        }
        file = open()?;
    }
    file.write_all(text.as_bytes())
}

/// The lines of the log at `path`, oldest first, the older half included. Empty when there is none.
pub fn read_disk_log(path: &Path) -> Vec<String> {
    [rotated(path), path.to_owned()]
        .iter()
        .filter_map(|file| std::fs::read(file).ok())
        .flat_map(|bytes| {
            String::from_utf8_lossy(&bytes)
                .lines()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .collect()
}

/// Print one composed line to stderr, and keep it in the memory tail and the disk log when those are
/// on. What the macros call. Best effort: a failed write (e.g. a full log disk) must not panic the calling task
/// and silently stop a background worker such as the delivery watcher.
pub fn emit(message: std::fmt::Arguments<'_>) {
    use std::io::Write;
    let line = line(message);
    if BUFFER_ON.load(Ordering::Relaxed) {
        with_buffer(|buffer| buffer.push(&line));
    }
    if DISK_ON.load(Ordering::Relaxed)
        && let Some(path) = &*DISK.lock().unwrap_or_else(|p| p.into_inner())
    {
        let _ = append_line(path, &line, DISK_LOG_MAX_BYTES);
    }
    let _ = writeln!(std::io::stderr(), "{line}");
}

/// One operator-facing line, timestamped, to stderr. Same argument shape as `eprintln!`.
#[macro_export]
macro_rules! opline {
    ($($arg:tt)*) => {
        $crate::oplog::emit(format_args!($($arg)*))
    };
}

/// An operator-facing line that only prints under [`VERBOSE_ENV`] — for output that does not inform
/// an operator decision. If a line answers "is it working" or "what went wrong", it is NOT this.
#[macro_export]
macro_rules! opline_verbose {
    ($($arg:tt)*) => {
        if $crate::oplog::verbose_enabled() {
            $crate::oplog::emit(format_args!($($arg)*));
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A panic hook must never wait on the buffer lock: a panic raised while this thread holds it
    /// would otherwise deadlock the daemon instead of crashing it.
    #[test]
    fn mark_without_waiting_does_not_block_on_a_held_lock() {
        let held = BUFFER.lock().unwrap_or_else(|p| p.into_inner());
        let expected_free = held.mark();
        assert_eq!(mark_without_waiting(), u64::MAX);
        drop(held);
        assert!(mark_without_waiting() >= expected_free);
    }

    // Run the actual macros outside libtest capture without redirecting the parent test's stderr.
    #[cfg(target_os = "linux")]
    #[test]
    fn operator_logging_survives_full_stderr() {
        const CHILD: &str = "MAXPLAYER_TEST_FULL_STDERR";
        if std::env::var_os(CHILD).is_some() {
            crate::opline!("watcher pass {}", 1);
            crate::opline_verbose!("verbose pass {}", 2);
            println!("continued after logging");
            return;
        }

        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child
            .args(["operator_logging_survives_full_stderr", "--nocapture"])
            .env(CHILD, "1")
            .env(VERBOSE_ENV, "1");

        // A no-op logger would also survive /dev/full. Check both messages on a healthy pipe.
        let healthy = child.output().unwrap();
        assert!(healthy.status.success());
        let stderr = String::from_utf8(healthy.stderr).unwrap();
        let messages: Vec<_> = stderr.lines().filter_map(split_stamp).map(|(_, msg)| msg).collect();
        assert_eq!(messages, ["watcher pass 1", "verbose pass 2"]);

        let full = std::fs::OpenOptions::new().write(true).open("/dev/full").unwrap();
        let output = child.stderr(full).output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success() && stdout.contains("continued after logging"), "{stdout}");
    }

    /// Writers that reach the limit together move the file once, so no line is lost. A lock belongs
    /// to an open file, so threads stand in for two daemons.
    #[test]
    fn writers_that_fill_the_disk_log_together_lose_no_line() {
        let dir = tempfile::tempdir().unwrap();
        for round in 0..20 {
            let path = dir.path().join(format!("{round}.log"));
            // 800 lines of 8 bytes: one move at 4000 bytes, and not enough for a second one.
            std::thread::scope(|scope| {
                for writer in 0..8 {
                    let path = &path;
                    scope.spawn(move || {
                        for i in 0..100 {
                            append_line(path, &format!("w{writer} {i:04}"), 4000).unwrap();
                        }
                    });
                }
            });
            let mut lines = read_disk_log(&path);
            lines.sort();
            lines.dedup();
            assert_eq!(lines.len(), 800, "round {round}");
        }
    }

    /// A full file that cannot be moved starts over, so the log never passes its limit.
    #[test]
    fn a_disk_log_that_cannot_be_moved_keeps_its_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(BUYER_LOG_FILE);
        std::fs::create_dir(rotated(&path)).unwrap();
        for i in 0..100 {
            append_line(&path, &format!("line {i}"), 100).unwrap();
        }
        assert!(std::fs::metadata(&path).unwrap().len() <= 100);
        assert_eq!(read_disk_log(&path).last().unwrap(), "line 99");
    }

    /// The disk log keeps whole lines in order across one rotation, never more than two files, and
    /// only its owner can read it. A path it cannot write is ignored.
    #[test]
    fn the_disk_log_rotates_once_and_stays_private() {
        let dir = std::env::temp_dir().join(format!("oplog-disk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(BUYER_LOG_FILE);
        assert!(read_disk_log(&path).is_empty());
        for i in 0..25 {
            append_line(&path, &format!("line {i:02}\nmore"), 130).unwrap();
        }
        // 13 bytes a line, 10 lines a file: 0-9 are gone, 10-19 rotated, 20-24 current.
        let lines = read_disk_log(&path);
        assert_eq!(lines.len(), 15, "{lines:?}");
        assert_eq!(
            (lines[0].as_str(), lines[14].as_str()),
            ("line 10 more", "line 24 more")
        );
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for file in [path.clone(), rotated(&path)] {
                let mode = std::fs::metadata(file).unwrap().permissions().mode();
                assert_eq!(mode & 0o777, 0o600);
            }
        }
        assert!(append_line(&dir.join("gone/x.log"), "x", 100).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // The process-wide switch is tested in a child process, so parallel tests' lines stay out.
    #[test]
    fn printed_lines_reach_the_disk_log_once_it_is_on() {
        const CHILD: &str = "MAXPLAYER_TEST_DISK_LOG";
        if let Some(path) = std::env::var_os(CHILD) {
            crate::opline!("before it is on");
            start_disk_log(PathBuf::from(path));
            crate::opline!("printed {}", 1);
            note_on_disk(format_args!("disk only"));
            note_panic_on_disk(format_args!("panicked"));
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(BUYER_LOG_FILE);
        std::fs::write(&path, "").unwrap();
        let run = |path: &Path| {
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "printed_lines_reach_the_disk_log_once_it_is_on",
                    "--nocapture",
                ])
                .env(CHILD, path)
                .output()
                .unwrap();
            assert!(child.status.success());
            String::from_utf8_lossy(&child.stderr).into_owned()
        };
        let stderr = run(&path);
        assert!(
            stderr.contains("printed 1") && !stderr.contains("disk only"),
            "{stderr}"
        );
        let lines = read_disk_log(&path);
        let messages: Vec<_> = lines
            .iter()
            .filter_map(|l| split_stamp(l))
            .map(|(_, m)| m)
            .collect();
        assert_eq!(messages, ["printed 1", "disk only", "panicked"]);
        // The file was there with the default mode; a link in its place is not followed.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
            let (target, link) = (dir.path().join("other"), dir.path().join("link"));
            std::fs::write(&target, "").unwrap();
            std::os::unix::fs::symlink(&target, &link).unwrap();
            run(&link);
            assert!(std::fs::read(&target).unwrap().is_empty());
        }
    }

    #[test]
    fn stamp_is_a_utc_date_time() {
        let stamp = stamp();
        assert_eq!(stamp.len(), STAMP_LEN, "expected YYYY-MM-DDTHH:MM:SSZ, got {stamp}");
        assert!(stamp.ends_with('Z'), "not UTC-marked: {stamp}");
        let (date, time) = stamp.trim_end_matches('Z').split_once('T').expect("T separator");
        let date: Vec<u32> = date.split('-').map(|f| f.parse().expect("date field")).collect();
        let time: Vec<u32> = time.split(':').map(|f| f.parse().expect("time field")).collect();
        assert_eq!((date.len(), time.len()), (3, 3), "{stamp}");
        assert!(date[0] >= 2024, "year: {stamp}");
        assert!((1..=12).contains(&date[1]) && (1..=31).contains(&date[2]), "{stamp}");
        assert!(time[0] < 24 && time[1] < 60 && time[2] < 60, "{stamp}");
    }

    /// Known instants, including every-field-single-digit ones (the only inputs where a missing
    /// `{:02}` is visible), a leap day, the last second of a leap year, and a century leap rule.
    #[test]
    fn unix_seconds_render_as_utc_date_times() {
        assert_eq!(format_unix(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_unix(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(format_unix(1_709_164_800 + 9 * 3600 + 5 * 60 + 3), "2024-02-29T09:05:03Z");
        assert_eq!(format_unix(1_735_689_599), "2024-12-31T23:59:59Z");
        assert_eq!(format_unix(1_735_689_600), "2025-01-01T00:00:00Z");
        assert_eq!(format_unix(1_796_122_915), "2026-12-01T11:01:55Z");
        assert_eq!(format_unix(4_107_542_400), "2100-03-01T00:00:00Z");
    }

    /// Every day across several years (leap and not) renders at the fixed width, and consecutive
    /// days never repeat or skip a date.
    #[test]
    fn every_day_renders_at_fixed_width_in_order() {
        let mut last = String::new();
        for day in 19_000..21_000u64 {
            let rendered = format_unix(day * 86_400 + 3_661);
            assert_eq!(rendered.len(), STAMP_LEN, "width drifted on day {day}: {rendered}");
            assert!(rendered > last, "day {day} not after the previous: {last} -> {rendered}");
            last = rendered;
        }
    }

    /// The whole point of #489: an operator-facing line arrives STAMPED, with the message intact
    /// after it. Asserting the rendered line is what proves the prefix is actually applied — the
    /// macro compiling proves nothing about what it prints.
    #[test]
    fn a_composed_line_is_stamped_and_keeps_its_message() {
        let rendered = line(format_args!("seller node live: pubkey={} jobs={}", "abc", 3));
        let (prefix, message) =
            split_stamp(&rendered).unwrap_or_else(|| panic!("not stamped: {rendered:?}"));
        assert_eq!(message, "seller node live: pubkey=abc jobs=3");
        assert_eq!(prefix.len(), STAMP_LEN, "stamp width wrong in {rendered:?}");
        let built = stamped("maxplayer 1.0 — seller starting, home /h");
        assert_eq!(split_stamp(&built).map(|(_, m)| m), Some("maxplayer 1.0 — seller starting, home /h"));
    }

    #[test]
    fn split_stamp_rejects_unstamped_lines() {
        assert_eq!(split_stamp("maxplayer-mint 1.0 — mint starting, dir /m"), None);
        assert_eq!(split_stamp("09:05:03Z old time-only stamp"), None);
        assert_eq!(split_stamp("2026-12-01T11:01:55Z"), None, "no message after the stamp");
        assert_eq!(
            split_stamp("2026-12-01T11:01:55Z lost the relay connection"),
            Some(("2026-12-01T11:01:55Z", "lost the relay connection"))
        );
    }

    /// The memory tail keeps the newest `cap` lines in order, numbers them so a mark taken earlier
    /// still names the same lines, and cuts an oversized line on a char boundary.
    #[test]
    fn the_line_buffer_keeps_the_newest_lines_in_order() {
        let mut buffer = LineBuffer::new(3);
        assert_eq!(buffer.mark(), 0);
        assert!(buffer.snapshot().is_empty());
        for n in 1..=5 {
            assert_eq!(buffer.push(&format!("line {n}")), n);
        }
        assert_eq!(buffer.mark(), 5);
        assert_eq!(
            buffer.snapshot(),
            vec![
                (3, "line 3".to_owned()),
                (4, "line 4".to_owned()),
                (5, "line 5".to_owned())
            ]
        );
        let long = "é".repeat(BUFFER_LINE_MAX_BYTES);
        buffer.push(&long);
        let kept = &buffer.snapshot()[2].1;
        assert!(kept.len() <= BUFFER_LINE_MAX_BYTES && long.starts_with(kept.as_str()));
        let mut none = LineBuffer::new(0);
        none.push("x");
        assert!(none.snapshot().is_empty());
        assert_eq!(none.mark(), 1);
    }

    /// The process-wide tail: off until started, then every printed line goes in with its stamp,
    /// and [`mark`] names the newest one. Other tests print concurrently, so this looks for its own
    /// lines rather than counting.
    #[test]
    fn emitted_lines_reach_the_memory_tail_once_it_is_on() {
        let tag = format!("oplog-buffer-test-{}", std::process::id());
        start_buffer();
        crate::opline!("{tag} first");
        let mark_after_first = mark();
        crate::opline!("{tag} second");
        let lines = buffered();
        let mine: Vec<&(u64, String)> = lines.iter().filter(|(_, l)| l.contains(&tag)).collect();
        assert_eq!(mine.len(), 2, "{lines:?}");
        assert!(mine[0].0 <= mark_after_first && mine[1].0 > mark_after_first);
        let (_, message) = split_stamp(&mine[0].1).expect("stamped");
        assert_eq!(message, format!("{tag} first"));
        assert!(lines.len() <= BUFFER_LINES);
    }

    /// The knob's parsing, without mutating process-global env (which races parallel tests).
    #[test]
    fn verbose_is_off_unless_explicitly_set() {
        assert!(!verbose_from(None), "absent must mean off");
        assert!(!verbose_from(Some("")), "empty must mean off");
        assert!(!verbose_from(Some("   ")), "whitespace must mean off");
        assert!(!verbose_from(Some("0")), "0 must mean off");
        assert!(verbose_from(Some("1")));
        assert!(verbose_from(Some("true")));
    }
}
