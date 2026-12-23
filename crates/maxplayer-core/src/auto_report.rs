//! Automatic error reports from the seller daemon (docs/specs/maxplayer-report.md §12): the
//! triggers and the bounded queue they go onto.
//!
//! This crate only decides WHEN something is worth a report and hands a [`Trigger`] to an
//! [`AutoReports`] handle. Building, redacting and sending the report is the `maxplayer` binary's job
//! (`report/auto.rs` there owns the payload builder, the redactor, the error ring and the signed
//! HTTP call). A push never waits: the queue holds [`QUEUE_CAP`] triggers, and a full queue drops the
//! newest one with one log line (§12.4), so a trigger can never delay or change what the buyer sees.

use crate::gateway::ReasonCode;

/// Triggers waiting for the background sender (§12.4).
pub const QUEUE_CAP: usize = 16;

/// Ring codes of the triggers that are not a published reason code (§12.2). A published job failure
/// uses its reason code (`execution_failed`, `delivery_failed`, `no_sentinel`).
pub mod code {
    /// The pre-run offer review did not pass before the deadline (published as `execution_failed`).
    pub const PRE_RUN_REVIEW_FAILED: &str = "pre_run_review_failed";
    /// The pre-run offer review refused the offer (published as `execution_failed`).
    pub const PRE_RUN_REVIEW_REFUSED: &str = "pre_run_review_refused";
    /// The seat's own review blocks its claim (#1057), once per job.
    pub const REVIEW_BLOCKED: &str = "review_blocked";
    /// The buyer rejected the delivered result (a 3407 seen in `on_reject`).
    pub const BUYER_REJECTED: &str = "buyer_rejected";
    /// A task of the daemon panicked.
    pub const DAEMON_PANIC: &str = "daemon_panic";
    /// A buyer feedback publish the relay did not confirm.
    pub const FEEDBACK_PUBLISH_UNCONFIRMED: &str = "feedback_publish_unconfirmed";
    /// Outbox publications (claims, results) that expired without a relay confirmation, after every
    /// retry the outbox made.
    pub const OUTBOX_PUBLISH_EXPIRED: &str = "outbox_publish_expired";
}

/// Whether a published feedback with `reason_code` is a bug worth a report (§12.2 trigger 1).
/// Business declines are not. Exhaustive on purpose: a new reason code must be decided here.
pub fn feedback_sends_report(reason_code: ReasonCode) -> bool {
    match reason_code {
        ReasonCode::ExecutionFailed | ReasonCode::DeliveryFailed | ReasonCode::NoSentinel => true,
        ReasonCode::BelowRate
        | ReasonCode::UnsupportedVersion
        | ReasonCode::MintIncompatible
        | ReasonCode::AtCapacity
        | ReasonCode::CapabilityMissing
        | ReasonCode::SessionExpired
        | ReasonCode::TurnTooLarge => false,
    }
}

/// One thing that happened and may become a report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Trigger {
    /// The ring code (§12.2): a reason code or one of [`code`].
    pub code: String,
    /// What happened, unredacted (the sender redacts it with everything else).
    pub message: String,
    /// The job (offer id) it is about, when there is one.
    pub job_id: Option<String>,
    /// The reason code the buyer saw, when feedback was published.
    pub reason_code: Option<String>,
    /// Unix seconds.
    pub at: u64,
    /// [`crate::oplog::mark`] when it happened: the report's log tail ends here.
    pub log_mark: u64,
}

impl Trigger {
    /// A trigger stamped now, with the current log mark.
    pub fn now(code: &str, message: impl Into<String>, job_id: Option<&str>) -> Self {
        Self::now_marked(code, message, job_id, crate::oplog::mark())
    }

    /// [`Self::now`] for a panic hook: never waits on the log buffer's lock
    /// ([`crate::oplog::mark_without_waiting`]).
    pub fn now_in_panic_hook(code: &str, message: impl Into<String>) -> Self {
        Self::now_marked(code, message, None, crate::oplog::mark_without_waiting())
    }

    fn now_marked(
        code: &str,
        message: impl Into<String>,
        job_id: Option<&str>,
        log_mark: u64,
    ) -> Self {
        Self {
            code: code.to_owned(),
            message: message.into(),
            job_id: job_id.map(str::to_owned),
            reason_code: None,
            at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
            log_mark,
        }
    }
}

/// What [`AutoReports::push`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pushed {
    Queued,
    /// The queue was full: this (newest) trigger was dropped and one line logged.
    DroppedFull,
    /// The sender is gone (stopped for the rest of this run): nothing to do.
    Closed,
}

/// The seller node's handle on the report queue. Cheap to clone; every push is non-blocking.
#[derive(Debug, Clone)]
pub struct AutoReports {
    tx: tokio::sync::mpsc::Sender<Trigger>,
}

impl AutoReports {
    /// A handle and the receiver the background sender reads, with a [`QUEUE_CAP`] queue.
    pub fn channel() -> (Self, tokio::sync::mpsc::Receiver<Trigger>) {
        Self::with_capacity(QUEUE_CAP)
    }

    pub fn with_capacity(cap: usize) -> (Self, tokio::sync::mpsc::Receiver<Trigger>) {
        let (tx, rx) = tokio::sync::mpsc::channel(cap.max(1));
        (Self { tx }, rx)
    }

    /// Queue `trigger` without waiting. A full queue drops it (the newest) and logs one line.
    pub fn push(&self, trigger: Trigger) -> Pushed {
        use tokio::sync::mpsc::error::TrySendError;
        match self.tx.try_send(trigger) {
            Ok(()) => Pushed::Queued,
            Err(TrySendError::Full(dropped)) => {
                crate::opline!(
                    "seller node auto report dropped: {QUEUE_CAP} reports already waiting ({}{})",
                    dropped.code,
                    dropped
                        .job_id
                        .as_deref()
                        .map(|id| format!(" job_id={id}"))
                        .unwrap_or_default()
                );
                Pushed::DroppedFull
            }
            Err(TrySendError::Closed(_)) => Pushed::Closed,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every reason code is decided: the three failures send, every business decline does not.
    #[test]
    fn every_reason_code_is_classified() {
        let all = [
            (ReasonCode::BelowRate, false),
            (ReasonCode::UnsupportedVersion, false),
            (ReasonCode::MintIncompatible, false),
            (ReasonCode::AtCapacity, false),
            (ReasonCode::CapabilityMissing, false),
            (ReasonCode::ExecutionFailed, true),
            (ReasonCode::DeliveryFailed, true),
            (ReasonCode::NoSentinel, true),
            (ReasonCode::SessionExpired, false),
            (ReasonCode::TurnTooLarge, false),
        ];
        for (reason, sends) in all {
            assert_eq!(feedback_sends_report(reason), sends, "{}", reason.as_str());
        }
    }

    #[test]
    fn a_full_queue_drops_the_newest_without_waiting() {
        let (handle, mut rx) = AutoReports::with_capacity(2);
        for n in 0..2 {
            assert_eq!(
                handle.push(Trigger::now("execution_failed", format!("{n}"), None)),
                Pushed::Queued
            );
        }
        assert_eq!(
            handle.push(Trigger::now(
                "execution_failed",
                "newest",
                Some(&"a".repeat(64))
            )),
            Pushed::DroppedFull
        );
        assert_eq!(rx.try_recv().unwrap().message, "0");
        assert_eq!(rx.try_recv().unwrap().message, "1");
        assert!(rx.try_recv().is_err(), "the newest was dropped");
        drop(rx);
        assert_eq!(handle.push(Trigger::now("x", "y", None)), Pushed::Closed);
    }

    #[test]
    fn a_trigger_carries_the_log_mark_and_the_time() {
        let before = crate::oplog::mark();
        let trigger = Trigger::now(code::REVIEW_BLOCKED, "blocked", Some("j"));
        assert!(trigger.log_mark >= before);
        assert!(trigger.at > 1_700_000_000);
        assert_eq!(trigger.job_id.as_deref(), Some("j"));
        assert_eq!(trigger.reason_code, None);
    }
}
