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
//! Nothing here is durable and nothing here is money-path; it is what a human reads.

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

/// Best-effort console only: an I/O error (e.g. a full log disk) must not panic the
/// calling task and silently stop a background worker such as the delivery watcher.
#[doc(hidden)]
pub fn emit(message: std::fmt::Arguments<'_>) {
    use std::io::Write;
    let rendered = line(message);
    let _ = writeln!(std::io::stderr(), "{rendered}");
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
            $crate::opline!($($arg)*);
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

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
