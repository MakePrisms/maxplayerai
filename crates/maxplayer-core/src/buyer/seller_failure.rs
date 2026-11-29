//! Why the awarded seller failed a turn: the reason code and text of its failure FEEDBACK, kept in
//! the buyer store (`seller_failures`) so `get_job`, the swarm engine and the daemon log can show
//! it instead of a bare `refused`.
//!
//! The `reason_code` TAG stays the only thing any decision reads (release, session end). The text
//! is seller-authored: it is cleaned and capped ([`job_lifecycle::clean_seller_reason`]) and only
//! ever displayed.
use super::store::SellerFailure;
use super::*;

/// The feedback's `reason_code` tag (`unknown` when it carries none).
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

/// Record the failure the awarded seller reported for turn `key` (the job id for turn 1, else the
/// follow-up id), then read and keep its text. Call after the release, outside the money lock: the
/// private read goes to the relay. Store errors only cost the display, never the release.
pub(super) async fn record(
    context: &BuyerContext,
    key: &str,
    job_id: &str,
    event: &nostr_sdk::Event,
) -> SellerFailure {
    let reason_code = reason_code(event);
    let feedback_id = event.id.to_hex();
    let _ =
        context
            .store
            .record_seller_failure(key, job_id, &reason_code, &feedback_id, now_unix());
    let reason = read_reason(context, job_id, event).await;
    if let Some(reason) = &reason {
        let _ = context
            .store
            .set_seller_failure_reason(key, &feedback_id, reason);
    }
    SellerFailure {
        reason_code,
        reason,
        feedback_id,
    }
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
