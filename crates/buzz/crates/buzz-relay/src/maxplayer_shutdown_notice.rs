//! MAXPLAYER: a NIP-01 `NOTICE` to every live connection when graceful shutdown starts.
//!
//! Graceful shutdown already closes each socket with `1012 Service Restart` after a 5 s grace
//! (`serve` in `main.rs`). Clients connected when the relay goes down for a planned window otherwise
//! learn nothing until they reconnect and hit the host's maintenance `503`. This module words one
//! notice, sent at the start of the grace: the host's planned-maintenance window when one is
//! announced (the same flag file nginx serves at `/maintenance.json`, see maxplayerai
//! `nix/maintenance.nix`), else a plain restart.
//!
//! Every notice starts with [`NOTICE_PREFIX`] so a client can recognise it without parsing prose.
//! The flag is operator text: only the documented fields are read, a window whose `until` has
//! passed is ignored, and the reason is cleaned and cut to [`REASON_MAX_CHARS`] characters.

use std::path::Path;

use chrono::{DateTime, Utc};

/// Start of every shutdown notice (NIP-01 machine-readable prefix style).
pub const NOTICE_PREFIX: &str = "restarting: ";

/// Longest reason shown, in characters (an ellipsis marks a cut).
pub const REASON_MAX_CHARS: usize = 120;

/// The flag is a few hundred bytes; a larger file is not the document we expect.
const FLAG_MAX_BYTES: u64 = 4 * 1024;

/// How long shutdown waits for the flag read before sending a plain restart notice.
const FLAG_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

/// Read the maintenance flag at `path`. `None` when there is no flag, or it is a symlink or not a
/// regular file, is larger than [`FLAG_MAX_BYTES`], or is not UTF-8 (the maintenance CLI refuses a
/// symlinked flag too). The file is opened once and the read is bounded, so a file swapped after
/// the check cannot make it read more. A blocking read of one small local file.
pub fn read_flag(path: &Path) -> Option<String> {
    use std::io::Read as _;
    if !std::fs::symlink_metadata(path).ok()?.is_file() {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > FLAG_MAX_BYTES {
        return None;
    }
    let mut text = String::new();
    file.take(FLAG_MAX_BYTES + 1)
        .read_to_string(&mut text)
        .ok()?;
    (text.len() as u64 <= FLAG_MAX_BYTES).then_some(text)
}

/// Send the shutdown notice to every live connection, when the relay is configured with a flag path
/// (`MAXPLAYER_MAINTENANCE_FLAG`; `None` sends nothing, the upstream behaviour). Returns how many
/// connections it was queued on and the text.
///
/// The flag is read off the async runtime and given [`FLAG_READ_TIMEOUT`]; a read that does not
/// finish in time sends the plain restart notice.
pub async fn send(
    flag_path: Option<&Path>,
    connections: &crate::state::ConnectionManager,
    now: DateTime<Utc>,
) -> Option<(usize, String)> {
    let path = flag_path?.to_path_buf();
    let flag = tokio::time::timeout(
        FLAG_READ_TIMEOUT,
        tokio::task::spawn_blocking(move || read_flag(&path)),
    )
    .await
    .ok()
    .and_then(Result::ok)
    .flatten();
    let notice = shutdown_notice(flag.as_deref(), now);
    Some((connections.broadcast_notice(&notice), notice))
}

/// The notice for a shutdown starting at `now`, given the flag document (if any).
pub fn shutdown_notice(flag: Option<&str>, now: DateTime<Utc>) -> String {
    match flag.and_then(|document| planned_window(document, now)) {
        Some((until, reason)) if reason.is_empty() => {
            format!("{NOTICE_PREFIX}planned maintenance until {until}; reconnect after it ends")
        }
        Some((until, reason)) => format!(
            "{NOTICE_PREFIX}planned maintenance until {until} (reason: {reason:?}); reconnect \
             after it ends"
        ),
        None => format!("{NOTICE_PREFIX}the relay is restarting; reconnect in a few seconds"),
    }
}

/// `(until, cleaned reason)` for a current planned window; `None` for anything else.
fn planned_window(document: &str, now: DateTime<Utc>) -> Option<(String, String)> {
    let value: serde_json::Value = serde_json::from_str(document).ok()?;
    let flag = |name: &str| value.get(name).and_then(serde_json::Value::as_bool) == Some(true);
    if !flag("maintenance") || !flag("planned") {
        return None;
    }
    let until = value.get("until").and_then(serde_json::Value::as_str)?;
    let until_at = DateTime::parse_from_rfc3339(until)
        .ok()?
        .with_timezone(&Utc);
    if until_at <= now {
        return None;
    }
    let reason = value
        .get("reason")
        .and_then(serde_json::Value::as_str)
        .map(clean_reason)
        .unwrap_or_default();
    // `until` is re-rendered from the parsed instant (`YYYY-MM-DDTHH:MM:SSZ`), never echoed: RFC 3339
    // allows long fractions and offsets the client's strict format does not.
    Some((
        until_at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        reason,
    ))
}

/// The reason as shown: invisible format characters dropped, control characters (and the Unicode
/// line/paragraph separators) as spaces, whitespace runs collapsed, cut to [`REASON_MAX_CHARS`].
/// Same rules as the maxplayer client's `relay_maintenance::clean_reason`.
pub fn clean_reason(raw: &str) -> String {
    let flattened: String = raw
        .chars()
        .filter(|&c| !invisible_format(c))
        .map(|c| {
            if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') {
                ' '
            } else {
                c
            }
        })
        .collect();
    let collapsed = flattened.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= REASON_MAX_CHARS {
        return collapsed;
    }
    let mut cut: String = collapsed.chars().take(REASON_MAX_CHARS - 1).collect();
    cut.push('…');
    cut
}

/// Invisible format characters (Unicode `Cf`): bidi controls, zero-width characters, the soft
/// hyphen, invisible operators and the tag block. They can reorder or hide text.
fn invisible_format(c: char) -> bool {
    matches!(c, '\u{ad}' | '\u{600}'..='\u{605}' | '\u{61c}' | '\u{6dd}' | '\u{70f}'
        | '\u{890}' | '\u{891}' | '\u{8e2}' | '\u{180e}' | '\u{200b}'..='\u{200f}'
        | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{206f}'
        | '\u{feff}' | '\u{fff9}'..='\u{fffb}' | '\u{110bd}' | '\u{110cd}'
        | '\u{13430}'..='\u{1343f}' | '\u{1bca0}'..='\u{1bca3}' | '\u{1d173}'..='\u{1d17a}'
        | '\u{e0000}'..='\u{e007f}')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-04T18:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn flag(until: &str, reason: &str) -> String {
        serde_json::json!({
            "maintenance": true, "planned": true, "since": "2026-12-04T17:50:00Z",
            "until": until, "reason": reason, "retry_after_secs": 30
        })
        .to_string()
    }

    #[test]
    fn a_current_window_is_named_with_its_reason() {
        let notice = shutdown_notice(Some(&flag("2026-12-04T18:20:00Z", "relay upgrade")), now());
        assert_eq!(
            notice,
            "restarting: planned maintenance until 2026-12-04T18:20:00Z (reason: \"relay \
             upgrade\"); reconnect after it ends"
        );
        let bare = shutdown_notice(Some(&flag("2026-12-04T18:20:00Z", "")), now());
        assert_eq!(
            bare,
            "restarting: planned maintenance until 2026-12-04T18:20:00Z; reconnect after it ends"
        );
    }

    #[test]
    fn anything_but_a_current_planned_window_is_a_plain_restart() {
        let plain = "restarting: the relay is restarting; reconnect in a few seconds";
        let unplanned = serde_json::json!({
            "maintenance": true, "planned": false, "until": "2026-12-04T18:20:00Z"
        })
        .to_string();
        for document in [
            None,
            Some("not json".to_owned()),
            Some("{}".to_owned()),
            Some(unplanned),
            Some(flag("2026-12-04T18:00:00Z", "ended exactly now")),
            Some(flag("2026-12-04T17:00:00Z", "stale")),
            Some(flag("tomorrow", "bad timestamp")),
        ] {
            assert_eq!(
                shutdown_notice(document.as_deref(), now()),
                plain,
                "{document:?}"
            );
        }
    }

    #[test]
    fn every_notice_carries_the_prefix() {
        for document in [None, Some(flag("2026-12-04T18:20:00Z", "x"))] {
            assert!(shutdown_notice(document.as_deref(), now()).starts_with(NOTICE_PREFIX));
        }
    }

    #[test]
    fn the_reason_is_cleaned_and_bounded() {
        assert_eq!(
            clean_reason("up\u{202e}grade\u{200b}\n now\u{2028}\tdone\u{e0041}"),
            "upgrade now done"
        );
        let long = clean_reason(&"x".repeat(500));
        assert_eq!(long.chars().count(), REASON_MAX_CHARS);
        assert!(long.ends_with('…'));
        let notice = shutdown_notice(
            Some(&flag(
                "2026-12-04T18:20:00Z",
                "line one\n[\"EVENT\"] \u{202e}",
            )),
            now(),
        );
        assert!(
            !notice.contains('\n') && !notice.contains('\u{202e}'),
            "{notice}"
        );
        // A quote in the reason is escaped, so it cannot close the quoted reason early.
        assert!(
            notice.contains(r#"(reason: "line one [\"EVENT\"]")"#),
            "{notice}"
        );
    }

    #[test]
    fn until_is_rerendered_in_the_canonical_form() {
        let notice = shutdown_notice(
            Some(&flag("2026-12-04t19:50:00.123456789123+01:30", "x")),
            now(),
        );
        assert!(notice.contains("until 2026-12-04T18:20:00Z "), "{notice}");
    }

    #[tokio::test]
    async fn send_is_off_without_a_flag_path_and_reads_the_flag_with_one() {
        use std::sync::atomic::AtomicU8;
        use std::sync::Arc;
        let manager = crate::state::ConnectionManager::new();
        // The notice rides the control channel (`rx` here); the data channel is unused.
        let (ctrl_tx, mut rx) = tokio::sync::mpsc::channel(8);
        let cancel = tokio_util::sync::CancellationToken::new();
        manager.register(
            uuid::Uuid::new_v4(),
            tokio::sync::mpsc::channel(8).0,
            ctrl_tx,
            tokio::sync::mpsc::channel(1).0,
            None,
            cancel.clone(),
            buzz_core::tenant::CommunityId::from_uuid(uuid::Uuid::from_u128(1)),
            Arc::new(AtomicU8::new(0)),
            Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
            3,
            crate::state::CommunityConnectionControl::new(cancel),
        );

        assert_eq!(
            send(None, &manager, now()).await,
            None,
            "no flag path: upstream behaviour"
        );
        assert!(rx.try_recv().is_err());

        let dir = std::env::temp_dir().join(format!("buzz-shutdown-send-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("active.json");
        let (sent, notice) = send(Some(&path), &manager, now())
            .await
            .expect("configured");
        assert_eq!(sent, 1);
        assert_eq!(
            notice,
            shutdown_notice(None, now()),
            "no flag file: a plain restart"
        );
        std::fs::write(&path, flag("2026-12-04T18:20:00Z", "relay upgrade")).unwrap();
        let (_, notice) = send(Some(&path), &manager, now())
            .await
            .expect("configured");
        assert!(notice.contains("until 2026-12-04T18:20:00Z"), "{notice}");
        let frames: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert_eq!(frames.len(), 2);
        // Each call queues its own text: the plain restart first, then the planned window.
        let first = format!("{:?}", frames[0]);
        let second = format!("{:?}", frames[1]);
        assert!(!first.contains("until"), "{first}");
        assert!(second.contains("until 2026-12-04T18:20:00Z"), "{second}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_flag_file_is_read_only_when_small_and_regular() {
        let dir =
            std::env::temp_dir().join(format!("buzz-shutdown-notice-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("active.json");
        assert_eq!(read_flag(&path), None, "no flag");
        std::fs::write(&path, flag("2026-12-04T18:20:00Z", "relay upgrade")).unwrap();
        assert!(read_flag(&path).is_some_and(|text| text.contains("relay upgrade")));
        std::fs::write(&path, "x".repeat(FLAG_MAX_BYTES as usize + 1)).unwrap();
        assert_eq!(read_flag(&path), None, "oversized");
        assert_eq!(read_flag(&dir), None, "a directory is not a flag");
        std::fs::write(&path, flag("2026-12-04T18:20:00Z", "relay upgrade")).unwrap();
        let link = dir.join("link.json");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert_eq!(read_flag(&link), None, "a symlinked flag is refused");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
