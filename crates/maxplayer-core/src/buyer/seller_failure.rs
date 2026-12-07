//! Why the awarded seller failed a turn: the reason code and text of its failure FEEDBACK, kept in
//! the buyer store (`seller_failures`) so `get_job`, the swarm engine and the daemon log can show
//! it instead of a bare `refused`.
//!
//! The `reason_code` TAG stays the only thing any decision reads (release, session end); the copy
//! kept here is limited to a short token ([`reason_code`]). The text is seller-authored: it is cleaned
//! and capped ([`job_lifecycle::clean_seller_reason`]) and only ever displayed.
//!
//! The failure is read first ([`read`], outside the money lock: a private job's text is one relay
//! read) and saved under the money lock together with the release ([`save`]), so nothing that sees
//! the turn refused or the job released can see it without its reason.
use super::store::SellerFailure;
use super::*;

/// The longest `reason_code` the buyer keeps, in bytes.
const REASON_CODE_MAX_BYTES: usize = 64;

/// The feedback's `reason_code` tag as the buyer keeps and shows it: a token of ASCII letters,
/// digits, `_`, `-` and `.` of at most [`REASON_CODE_MAX_BYTES`]; `unknown` when the tag is
/// missing or anything else (on a follow-up the code is not checked against a known set, and it
/// reaches log lines and outcomes).
pub(super) fn reason_code(event: &nostr_sdk::Event) -> String {
    event
        .tags
        .iter()
        .find_map(|t| {
            let p = t.as_slice();
            (p.first().map(String::as_str) == Some("reason_code"))
                .then(|| p.get(1).cloned())
                .flatten()
        })
        .filter(|code| {
            !code.is_empty()
                && code.len() <= REASON_CODE_MAX_BYTES
                && code
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
        })
        .unwrap_or_else(|| "unknown".into())
}

/// A private carrier holds its text encrypted (`seller_node::privacy::is_private`).
fn private_carrier(event: &nostr_sdk::Event) -> bool {
    let has = |name: &str, value: Option<&str>| {
        event.tags.iter().any(|t| {
            let p = t.as_slice();
            p.first().map(String::as_str) == Some(name)
                && value.is_none_or(|v| p.get(1).map(String::as_str) == Some(v))
        })
    };
    has("visibility", Some("private")) || (has("job", None) && !has("visibility", Some("public")))
}

/// The seller's reason text for this failure feedback: its content on a public job; on a private
/// job, the decrypted content as the job view reads it (one bounded relay read). `None` when there
/// is none or it cannot be read yet.
async fn read_reason(
    context: &BuyerContext,
    job_id: &str,
    event: &nostr_sdk::Event,
) -> Option<String> {
    if !private_carrier(event) {
        return job_lifecycle::clean_seller_reason(&event.content);
    }
    // A private carrier with no text has no `content-id`: nothing to read, so no relay read.
    let has_content = event.tags.iter().any(|t| {
        let p = t.as_slice();
        p.first().map(String::as_str) == Some("content-id")
            && p.get(1).is_some_and(|id| !id.is_empty())
    });
    if !has_content {
        return None;
    }
    let keys = buyer_keys(&context.home).ok()?;
    let view = job_lifecycle::fetch_job_view_async(
        &context.home,
        &keys,
        job_id,
        RELAY_TIMEOUT,
        now_unix() as u64,
    )
    .await
    .ok()?;
    let id = event.id.to_hex();
    view.claims
        .into_iter()
        .find(|c| c.claim_id == id)
        .and_then(|c| c.reason)
}

/// The failure the awarded seller reported in `event` for a turn of `job_id`: its code and its text.
/// Call BEFORE taking the money lock (a private job's text is a bounded relay read), and only for a
/// feedback that already passed the cheap author/turn checks, so a stranger's feedback costs no read.
pub(super) async fn read(
    context: &BuyerContext,
    job_id: &str,
    event: &nostr_sdk::Event,
) -> SellerFailure {
    SellerFailure {
        reason_code: reason_code(event),
        reason: read_reason(context, job_id, event).await,
        feedback_id: event.id.to_hex(),
    }
}

/// Fill in the text of `view`'s job's kept failures that have none (a private job whose relay read
/// missed it), from the decrypted text `view` already carries for that feedback, cleaned again here
/// so the store never depends on how a view was built. Store errors only cost the display.
/// Returns the keys this call filled (another failure of the same job may still have no text).
pub(super) fn backfill(context: &BuyerContext, view: &job_lifecycle::JobView) -> Vec<String> {
    let Ok(missing) = context.store.seller_failures_without_reason(&view.job_id) else {
        return Vec::new();
    };
    let mut filled = Vec::new();
    for (key, feedback_id) in missing {
        let text = view
            .claims
            .iter()
            .find(|c| c.claim_id == feedback_id)
            .and_then(|c| c.reason.as_deref())
            .and_then(job_lifecycle::clean_seller_reason);
        if let Some(text) = text
            && context
                .store
                .fill_seller_failure_reason(&view.job_id, &key, &feedback_id, &text)
                .unwrap_or(false)
        {
            filled.push(key);
        }
    }
    filled
}

/// How long after a failure was kept without its text the daemon still reads it from the relay.
pub(super) const LATE_REASON_WINDOW_SECS: i64 = 600;
/// Relay reads per pass of the late-reason worker (each bounded by `RELAY_TIMEOUT`).
pub(super) const LATE_REASON_JOBS_PER_PASS: usize = 4;
/// Reads per job: 30, 60, 120 and 240 s apart, so a failure that never has text (a seller that sent
/// none) costs five reads, all inside [`LATE_REASON_WINDOW_SECS`].
pub(super) const LATE_REASON_MAX_TRIES: u32 = 5;
/// Jobs the late-reason query considers per pass (the window keeps it small; this only caps it).
const LATE_REASON_CANDIDATES: usize = 256;

/// The late-reason worker's own memory: per job, `(reads so far, next read at, newest failure
/// marker)`. Pruned every pass to the jobs that still have a failure without text inside the
/// window; a job whose marker moved (another turn of its session failed) starts again from zero.
#[derive(Default)]
pub(super) struct LateReads {
    due: std::collections::HashMap<String, (u32, i64, (i64, i64))>,
}

#[cfg(test)]
impl LateReads {
    /// Reads made so far for `job_id` (0 once it left the window and was pruned).
    pub(super) fn tries(&self, job_id: &str) -> u32 {
        self.due.get(job_id).map_or(0, |d| d.0)
    }
    pub(super) fn len(&self) -> usize {
        self.due.len()
    }
}

/// One pass of the daemon's late-reason worker: a private job's failure text is a relay read that
/// often lags the release, which kept only the code (`delivery_failed`). Read each job's view again,
/// at most [`LATE_REASON_JOBS_PER_PASS`] jobs a pass with a per-job backoff, and fill in what it now
/// names. Returns `(job_id, key)` of each failure this pass filled.
pub(super) async fn read_late_reasons(
    context: &BuyerContext,
    reads: &mut LateReads,
    now: i64,
) -> Vec<(String, String)> {
    let Ok(jobs) = context.store.jobs_with_failures_missing_text(
        now.saturating_sub(LATE_REASON_WINDOW_SECS),
        LATE_REASON_CANDIDATES,
    ) else {
        return Vec::new();
    };
    // Forget jobs that left the window, and restart a job whose newest failure is a new one.
    reads
        .due
        .retain(|job, d| jobs.iter().any(|(j, m)| j == job && *m == d.2));
    let tries = |reads: &LateReads, job: &str| reads.due.get(job).map_or(0, |d| d.0);
    let mut due: Vec<&(String, (i64, i64))> = jobs
        .iter()
        .filter(|(job, _)| {
            reads
                .due
                .get(job)
                .is_none_or(|d| d.0 < LATE_REASON_MAX_TRIES && now >= d.1)
        })
        .collect();
    // Never-read jobs first, then the fewest reads; oldest failure first within each (stable sort).
    due.sort_by_key(|(job, _)| tries(reads, job));
    due.truncate(LATE_REASON_JOBS_PER_PASS);
    if due.is_empty() {
        return Vec::new();
    }
    let Ok(keys) = buyer_keys(&context.home) else {
        return Vec::new();
    };
    let mut filled = Vec::new();
    for (job_id, marker) in due {
        let n = tries(reads, job_id);
        reads.due.insert(
            job_id.clone(),
            (n + 1, now.saturating_add(30_i64 << n), *marker),
        );
        let Ok(view) = job_lifecycle::fetch_job_view_async(
            &context.home,
            &keys,
            job_id,
            RELAY_TIMEOUT,
            now.max(0) as u64,
        )
        .await
        else {
            continue;
        };
        for key in backfill(context, &view) {
            filled.push((job_id.clone(), key));
        }
    }
    filled
}

/// The log line for a failure whose text was filled in after its release: which job or session
/// turn, and the seller's reason. `None` when nothing is stored for `key`.
pub(super) fn late_line(context: &BuyerContext, job_id: &str, key: &str) -> Option<String> {
    let followup = (key != job_id).then_some(key);
    let why = stored(context, key, followup)?;
    let what = match followup {
        None => format!("job {job_id}"),
        Some(fid) => match context
            .store
            .session_turns(job_id)
            .ok()
            .and_then(|turns| turns.into_iter().find(|t| t.followup_id == fid))
        {
            Some(t) => format!("session {job_id} turn {}", t.turn),
            None => format!("session {job_id} follow-up {fid}"),
        },
    };
    Some(format!(
        "buyer: {what} failed; the seller's reason, read late: {why}"
    ))
}

/// The failure as far as `event` says it without the relay: its code, and a public job's text (a
/// private job's text needs the relay read [`read`] does). For a release whose read was missed.
pub(super) fn read_local(event: &nostr_sdk::Event) -> SellerFailure {
    SellerFailure {
        reason_code: reason_code(event),
        reason: (!private_carrier(event))
            .then(|| job_lifecycle::clean_seller_reason(&event.content))
            .flatten(),
        feedback_id: event.id.to_hex(),
    }
}

/// Keep `failure` for turn `key` (the job id for turn 1, else the follow-up id). Call under the
/// money lock, in the same critical section as the release. Store errors only cost the display,
/// never the release.
pub(super) fn save(
    store: &store::BuyerStore,
    key: &str,
    job_id: &str,
    failure: &SellerFailure,
    now_unix: i64,
) {
    let _ = store.record_seller_failure(key, job_id, failure, now_unix);
}

/// `code: text` (or just `code`) for a log line or an outcome. A turn's feedback ends with
/// `(follow-up <id>)` / `(…; follow-up <id>)`; that id is noise once the turn is named.
pub(crate) fn describe(failure: &SellerFailure, followup_id: Option<&str>) -> String {
    let Some(reason) = failure.reason.as_deref() else {
        return failure.reason_code.clone();
    };
    let reason = match followup_id {
        Some(fid) => reason
            .replace(&format!(" (follow-up {fid})"), "")
            .replace(&format!("; follow-up {fid})"), ")"),
        None => reason.to_owned(),
    };
    format!("{}: {reason}", failure.reason_code)
}

/// The stored failure of turn `key`, described; `None` when none was recorded (or unreadable).
pub(super) fn stored(
    context: &BuyerContext,
    key: &str,
    followup_id: Option<&str>,
) -> Option<String> {
    context
        .store
        .seller_failure(key)
        .ok()
        .flatten()
        .map(|f| describe(&f, followup_id))
}

/// `get_job`'s JSON for a stored failure: `{reason_code, reason}`.
pub(super) fn json(context: &BuyerContext, key: &str, followup_id: Option<&str>) -> Option<Value> {
    let failure = context.store.seller_failure(key).ok().flatten()?;
    let reason = failure.reason.as_ref().map(|_| {
        let described = describe(&failure, followup_id);
        described
            .strip_prefix(&format!("{}: ", failure.reason_code))
            .map(str::to_owned)
            .unwrap_or(described)
    });
    Some(json!({"reason_code": failure.reason_code, "reason": reason}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failure(code: &str, reason: Option<&str>) -> SellerFailure {
        SellerFailure {
            reason_code: code.into(),
            reason: reason.map(str::to_owned),
            feedback_id: "f".into(),
        }
    }

    #[test]
    fn a_sellers_reason_is_kept_on_one_line_and_capped() {
        use job_lifecycle::{SELLER_REASON_MAX_BYTES, clean_seller_reason};
        assert_eq!(clean_seller_reason(""), None);
        assert_eq!(clean_seller_reason(" \n\t\u{7}\u{1b} "), None);
        assert_eq!(
            clean_seller_reason("answer is 5950 bytes,\nover the\r\n4076-byte \u{1b}[31m cap\t "),
            Some("answer is 5950 bytes, over the 4076-byte [31m cap".into())
        );
        // Invisible format characters (bidi overrides, zero-width, tag characters) are dropped, not
        // turned into spaces; text made only of them is nothing.
        assert_eq!(
            clean_seller_reason("over\u{202e}flow \u{200b}\u{2066}cap\u{e0041}\u{feff}"),
            Some("overflow cap".into())
        );
        assert_eq!(clean_seller_reason("\u{200b}\u{202e} \u{e0041}"), None);
        // Capped on a character boundary, the cut marked.
        let long = "é".repeat(SELLER_REASON_MAX_BYTES);
        let kept = clean_seller_reason(&long).unwrap();
        assert!(kept.len() <= SELLER_REASON_MAX_BYTES, "{}", kept.len());
        assert!(kept.ends_with('…'));
        assert!(kept.trim_end_matches('…').chars().all(|c| c == 'é'));
        let exact = "a".repeat(SELLER_REASON_MAX_BYTES);
        assert_eq!(
            clean_seller_reason(&exact),
            Some(exact.clone()),
            "at the cap: kept whole"
        );
    }

    /// Without the relay, a public feedback's text is kept; a private carrier's content (ciphertext
    /// or a placeholder) never is.
    #[test]
    fn read_local_keeps_only_a_public_text() {
        use crate::gateway::{EventDraft, TagSpec, nostr::event_builder};
        let keys = nostr_sdk::Keys::generate();
        let event = |tags: Vec<TagSpec>| {
            let draft = EventDraft::new(7000, tags, "answer\nover the cap");
            event_builder(&draft).unwrap().sign_with_keys(&keys).unwrap()
        };
        let code = TagSpec::new(["reason_code", "delivery_failed"]);
        let public = read_local(&event(vec![code.clone()]));
        assert_eq!(public.reason_code, "delivery_failed");
        assert_eq!(public.reason.as_deref(), Some("answer over the cap"));
        let private = read_local(&event(vec![
            code.clone(),
            TagSpec::new(["visibility", "private"]),
        ]));
        assert_eq!(private.reason_code, "delivery_failed");
        assert_eq!(private.reason, None);
        let forged = read_local(&event(vec![TagSpec::new(["reason_code", "a b"])]));
        assert_eq!(forged.reason_code, "unknown");
    }

    #[test]
    fn describe_names_the_code_and_drops_the_follow_up_id() {
        let fid = "ab".repeat(32);
        assert_eq!(
            describe(&failure("delivery_failed", None), Some(&fid)),
            "delivery_failed"
        );
        assert_eq!(
            describe(
                &failure(
                    "delivery_failed",
                    Some(&format!("too long (follow-up {fid})"))
                ),
                Some(&fid)
            ),
            "delivery_failed: too long"
        );
        assert_eq!(
            describe(
                &failure(
                    "turn_too_large",
                    Some(&format!(
                        "too large (needs 9 sealed bytes; limit 4; follow-up {fid})"
                    ))
                ),
                Some(&fid)
            ),
            "turn_too_large: too large (needs 9 sealed bytes; limit 4)"
        );
        // Another turn's id is not ours to strip.
        assert_eq!(
            describe(&failure("x", Some("t (follow-up other)")), Some(&fid)),
            "x: t (follow-up other)"
        );
    }
}
