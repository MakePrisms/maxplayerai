//! Turn 1 of a job pinned to a HOOK entry (docs/specs/hook-agents.md §6–§7): the seller's own agent
//! behind a blocking command. Everything before this point (review, budget probe, creq, pin) and
//! after it (`deliver_inline`, `fail_job_with_feedback`) is the existing machinery.
use super::*;
use crate::hook::{self, JobOutcome};

/// The answer cap a hook is told and held to: the same constant `deliver_inline` enforces.
pub(super) const HOOK_ANSWER_MAX_BYTES: usize = INLINE_ANSWER_MAX_BYTES;

pub(super) const HOOK_DELIVERY_REFUSED_FEEDBACK: &str =
    "seller's agent could not deliver an inline answer for this job; nothing was delivered";

/// The buyer's text for a turn-1 `cannot_deliver`: [`HOOK_DELIVERY_REFUSED_FEEDBACK`], then the
/// hook's own reason cleaned and capped by [`crate::hook::buyer_reason`] (none: the static text).
pub(super) fn hook_declined_feedback(reason: &str) -> String {
    match crate::hook::buyer_reason(reason) {
        Some(reason) => {
            format!("{HOOK_DELIVERY_REFUSED_FEEDBACK}; the seller's hook said: {reason}")
        }
        None => HOOK_DELIVERY_REFUSED_FEEDBACK.to_owned(),
    }
}

/// The hook answered, but its answer and this offer's task together exceed one delivery review.
const HOOK_ANSWER_TOO_LARGE_TO_REVIEW_FEEDBACK: &str = "seller's agent answered, but the answer and \
     this task together are too large for the delivery review; nothing was delivered";

impl SellerNodeRunner {
    /// Run a job on a hook entry and deliver or fail it. Called by `execute_job` after the review
    /// gate, the delivery-budget probe, the creq read, `assign_agent` and `mark_executing`.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn execute_hook_job(
        &self,
        job_id: &str,
        offer: &crate::seller_node::store::Offer,
        size_check: bool,
        stored_creq: &str,
        harness: usize,
        argv: &[String],
        label: &str,
        kind: &crate::seller_agents::AgentKind,
    ) {
        let buyer = offer.buyer_pubkey.clone();
        // §3.1: an offer row without `inline` is a delivery a hook cannot make (it has no git route).
        // `execute_job` hands a hook the offer as the buyer declared it: when only the worst-case
        // inline reservation failed, it passes `size_check` and the real answer is measured before
        // delivery (`deliver_hook_answer`) instead of the job failing before the hook runs.
        if !offer.accepts_delivery.iter().any(|m| m == gateway::DELIVERY_MODE_INLINE) {
            opline!(
                "seller node hook job_id={job_id}: offer does not (or no longer) accept inline delivery; a hook cannot deliver git"
            );
            self.fail_job_with_feedback(job_id, &buyer, ReasonCode::DeliveryFailed, HOOK_DELIVERY_REFUSED_FEEDBACK, None)
                .await;
            return;
        }

        let invocation = job_id.to_owned();
        let workdir = job_workdir(self.node.home(), job_id);
        let session_job = self.hook_session_job(job_id);
        // `execute_job` re-delivers a staged answer before dispatch; this re-check covers the window
        // since. An unreadable row is not an absent one: defer rather than run the hook again.
        let staged = match self.node.store().hook_outcome(&invocation) {
            Ok(staged) => staged,
            Err(error) => {
                opline!(
                    "seller node execute defer job_id={job_id}: staged hook outcome unreadable ({error}); retried on the next re-drive"
                );
                return;
            }
        };
        let (status, answer, wall_ms) = match staged {
            // §7.1: a staged outcome is re-delivered, never re-run — its answer may already be bound.
            Some(row) => {
                opline!("seller node hook job_id={job_id}: re-delivering the staged outcome (hook not re-run)");
                (row.status, row.answer, row.wall_time_ms)
            }
            None => {
                // §5.1: a group a crashed daemon left running for THIS invocation dies before the
                // re-drive touches its directory; then the new call gets the next attempt number.
                // An earlier call that cannot be shown stopped keeps its journal entry and defers this
                // one: running the invocation again could overlap it in the same directory.
                if !reap_journaled_groups(self.node.store(), Some(&invocation)) {
                    opline!(
                        "seller node execute defer job_id={job_id}: an earlier hook call is not resolved; not re-run (retried on the next re-drive)"
                    );
                    return;
                }
                let attempt = match self.node.store().begin_hook_attempt(&invocation, job_id, now_unix()) {
                    Ok(Some(attempt)) => attempt,
                    Ok(None) => {
                        opline!(
                            "seller node execute defer job_id={job_id}: an earlier hook call is still journaled; not re-run (retried on the next re-drive)"
                        );
                        return;
                    }
                    Err(error) => {
                        opline!("seller node hook job_id={job_id}: attempt journal failed ({error})");
                        self.fail_job_with_feedback(job_id, &buyer, ReasonCode::ExecutionFailed, EXEC_FAILURE_FEEDBACK, None)
                            .await;
                        return;
                    }
                };
                let inputs = match self.prepare_hook_dir(job_id, &workdir) {
                    Ok(inputs) => inputs,
                    Err(error) => {
                        opline!("seller node hook job_id={job_id}: inputs unavailable ({error})");
                        self.fail_job_with_feedback(job_id, &buyer, ReasonCode::ExecutionFailed, EXEC_FAILURE_FEEDBACK, None)
                            .await;
                        self.finish_hook_job(job_id, &workdir);
                        return;
                    }
                };
                let deadline = u64::try_from(offer.deadline_unix).unwrap_or(0);
                let now = u64::try_from(now_unix()).unwrap_or(0);
                let event = hook::job_event(
                    &invocation,
                    attempt,
                    HOOK_ANSWER_MAX_BYTES,
                    job_id,
                    1,
                    session_job,
                    &offer.task,
                    offer.output.as_deref(),
                    inputs.as_deref(),
                    deadline.saturating_sub(hook::PUBLISH_MARGIN_SECS),
                    None,
                );
                let cutoff = hook::job_cutoff(deadline, now, std::time::Instant::now());
                opline!("seller node hook job_id={job_id}: running {label} (attempt {attempt})");
                let report = match self
                    .run_hook_call(job_id, argv, event, &workdir, cutoff, &invocation, attempt)
                    .await
                {
                    Ok(report) => report,
                    Err(error) => {
                        opline!("seller node hook job_id={job_id}: runner task failed ({error})");
                        self.fail_job_with_feedback(job_id, &buyer, ReasonCode::ExecutionFailed, EXEC_FAILURE_FEEDBACK, None)
                            .await;
                        self.finish_hook_job(job_id, &workdir);
                        return;
                    }
                };
                let wall_ms = u64::try_from(report.wall.as_millis()).unwrap_or(u64::MAX);
                match hook::classify_job(&report, HOOK_ANSWER_MAX_BYTES) {
                    // A session claim delivers `needs_input` / `out_of_time` as the result's
                    // `turn_status` (§5.1); a single-turn job delivers `done` only.
                    JobOutcome::Answer(answer)
                        if answer.status == hook::HookStatus::Done || session_job =>
                    {
                        let row = crate::seller_node::store::HookOutcomeRow {
                            invocation: invocation.clone(),
                            job_id: job_id.to_owned(),
                            turn: 1,
                            status: answer.status.as_str().to_owned(),
                            answer: answer.answer,
                            wall_time_ms: wall_ms,
                        };
                        match self.node.store().stage_hook_outcome(&row, now_unix()) {
                            Ok(row) => (row.status, row.answer, row.wall_time_ms),
                            Err(error) => {
                                opline!("seller node hook job_id={job_id}: outcome stage failed ({error})");
                                self.fail_job_with_feedback(job_id, &buyer, ReasonCode::ExecutionFailed, EXEC_FAILURE_FEEDBACK, None)
                                    .await;
                                self.finish_hook_job(job_id, &workdir);
                                return;
                            }
                        }
                    }
                    // §5.0 rule 3: a single-turn job has no next turn to ask a question in or to
                    // continue on. No strike: the hook answered the contract.
                    JobOutcome::Answer(answer) => {
                        opline!(
                            "seller node hook job_id={job_id}: status {} on a single-turn job; nothing delivered",
                            answer.status.as_str()
                        );
                        self.hook_refused(job_id, &buyer, &workdir).await;
                        return;
                    }
                    JobOutcome::TooLarge { bytes, cap } => {
                        opline!(
                            "seller node hook job_id={job_id}: answer is {bytes} bytes, over the {cap}-byte limit — refusing rather than delivering a cut answer"
                        );
                        // The buyer reads the limit, as on every other seat (#1426 review M1): a
                        // generic refusal reads as a broken seller and the same job is reposted.
                        // And the size: by how much is what the buyer needs to ask again.
                        let feedback = format!(
                            "{INLINE_ANSWER_TOO_LONG_FEEDBACK} (the answer was {bytes} bytes)"
                        );
                        self.hook_refused_with(job_id, &buyer, &workdir, &feedback)
                            .await;
                        return;
                    }
                    JobOutcome::CannotDeliver(reason) => {
                        opline!("seller node hook job_id={job_id}: hook declined to deliver ({reason})");
                        // The buyer reads the hook's own reason after the static text (cleaned,
                        // capped), as on a follow-up: without it a refusal reads as a broken seller.
                        let feedback = hook_declined_feedback(&reason);
                        self.hook_refused_with(job_id, &buyer, &workdir, &feedback)
                            .await;
                        return;
                    }
                    // §5.1: daemon shutdown stopped it. No verdict, no strike, not failed: the group is
                    // gone and the next start re-drives the job (attempt n+1).
                    JobOutcome::Interrupted => {
                        opline!("seller node hook job_id={job_id}: interrupted by daemon shutdown; re-driven at the next start");
                        return;
                    }
                    JobOutcome::OutOfTime { started } => {
                        opline!(
                            "seller node hook job_id={job_id}: {} the deadline cutoff; no strike",
                            if started { "killed at" } else { "not started: past" }
                        );
                        self.drop_harness(harness, Some(ExecutionFailure::DeadlineExceeded));
                        self.fail_job_with_feedback(job_id, &buyer, ReasonCode::ExecutionFailed, EXEC_FAILURE_FEEDBACK, None)
                            .await;
                        self.finish_hook_job(job_id, &workdir);
                        return;
                    }
                    JobOutcome::Broken(why) => {
                        opline!("seller node hook job_id={job_id}: hook broke the contract ({why})");
                        self.drop_harness(harness, Some(ExecutionFailure::Harness(Fault::Unproven)));
                        self.fail_job_with_feedback(job_id, &buyer, ReasonCode::ExecutionFailed, EXEC_FAILURE_FEEDBACK, None)
                            .await;
                        self.finish_hook_job(job_id, &workdir);
                        return;
                    }
                }
            }
        };
        let model = match kind {
            crate::seller_agents::AgentKind::Hook { model, .. } => model.as_deref(),
            _ => None,
        };
        self.deliver_hook_answer(job_id, offer, stored_creq, label, model, &status, &answer, wall_ms, session_job, size_check)
            .await;
    }

    /// Re-deliver a staged hook answer (§7.1) without consulting the live roster: the claim's pin
    /// names the entry that produced it. Its model is stated only while that exact entry is still
    /// configured. Called by `execute_job` before dispatch, after the review and delivery gates.
    pub(super) async fn redeliver_staged_hook_outcome(
        &self,
        job_id: &str,
        offer: &crate::seller_node::store::Offer,
        stored_creq: &str,
        row: crate::seller_node::store::HookOutcomeRow,
        size_check: bool,
    ) {
        let buyer = offer.buyer_pubkey.clone();
        let workdir = job_workdir(self.node.home(), job_id);
        if !offer.accepts_delivery.iter().any(|m| m == gateway::DELIVERY_MODE_INLINE) {
            opline!(
                "seller node hook job_id={job_id}: offer does not (or no longer) accept inline delivery; the staged answer cannot be delivered"
            );
            self.hook_refused(job_id, &buyer, &workdir).await;
            return;
        }
        let pin = self.node.store().claim_pin(job_id).ok().flatten();
        let label = pin.as_ref().map_or_else(|| "<hook>".to_owned(), |pin| pin.label.clone());
        let model = pin
            .as_ref()
            .and_then(|pin| self.agents.for_execution(Some((&pin.label, &pin.kind, &pin.fingerprint)), None, true))
            .and_then(|selected| match &selected.agent.kind {
                crate::seller_agents::AgentKind::Hook { model, .. } => model.clone(),
                _ => None,
            });
        opline!("seller node hook job_id={job_id}: re-delivering the staged outcome (hook not re-run)");
        let session_job = self.hook_session_job(job_id);
        self.deliver_hook_answer(
            job_id,
            offer,
            stored_creq,
            &label,
            model.as_deref(),
            &row.status,
            &row.answer,
            row.wall_time_ms,
            session_job,
            size_check,
        )
        .await;
    }

    /// Whether this hook job is turn 1 of a session (hook-agents §4, §8.1): this seat's claim carried
    /// `["session","1"]` and sessions are still on. A claim that cannot be read is no session.
    fn hook_session_job(&self, job_id: &str) -> bool {
        self.node.home().config.sessions.enabled()
            && self
                .node
                .store()
                .claim_advertised_session(job_id)
                .unwrap_or(false)
    }

    /// Deliver a hook's (staged) answer for turn 1 (§7 step 8–9). On a session claim the session row
    /// (`kind = hook`) is written in the delivery's own transaction and the job's hook state stays
    /// for the next turn; otherwise, or when nothing was delivered, the job's hook state goes.
    #[allow(clippy::too_many_arguments)]
    async fn deliver_hook_answer(
        &self,
        job_id: &str,
        offer: &crate::seller_node::store::Offer,
        stored_creq: &str,
        label: &str,
        model: Option<&str>,
        status: &str,
        answer: &str,
        wall_ms: u64,
        session_job: bool,
        size_check: bool,
    ) {
        let workdir = job_workdir(self.node.home(), job_id);
        let turn_status = crate::session::TurnStatus::parse(status);
        // A staged non-`done` status exists only for a session claim; sessions switched off since
        // leave nothing to ask the question in (§5.0 rule 3). Decided before the size check: such
        // a status cannot be delivered at any size.
        if !session_job && turn_status != Some(crate::session::TurnStatus::Done) {
            opline!(
                "seller node hook job_id={job_id}: status {status} without a session; nothing delivered"
            );
            self.hook_refused(job_id, &offer.buyer_pubkey, &workdir)
                .await;
            return;
        }
        // The status the result is tagged with: exactly what `deliver_inline_with` receives below.
        let delivered_status = turn_status.filter(|_| session_job);
        // Only the worst-case reservation failed before the hook ran: measure the result that will
        // be published (this answer and its `turn_status` tag) before anything is delivered.
        if size_check {
            let tags = crate::review::private::ResultTags {
                status: delivered_status.unwrap_or(crate::session::TurnStatus::Done),
                ..crate::review::private::ResultTags::NONE
            };
            match crate::review::private::seller_inline_answer_fits(
                self.node.home(),
                self.node.signer(),
                job_id,
                answer,
                tags,
            )
            .await
            {
                Ok(true) => {}
                Err(error) if !crate::review::permanent_error(&error) => {
                    opline!(
                        "seller node hook job_id={job_id}: delivery review size check failed ({error}); \
                         the staged answer is retried on the next re-drive"
                    );
                    return;
                }
                Ok(false) => {
                    opline!(
                        "seller node hook job_id={job_id}: the answer ({} bytes, status {status}) and this \
                         offer's task are too large for one delivery review; nothing delivered",
                        answer.len()
                    );
                    self.hook_refused_with(
                        job_id,
                        &offer.buyer_pubkey,
                        &workdir,
                        HOOK_ANSWER_TOO_LARGE_TO_REVIEW_FEEDBACK,
                    )
                    .await;
                    return;
                }
                // Not a size verdict (the answer's own body refused, or the review inputs unusable):
                // the generic refusal, not a claim that the answer was too large for the task.
                Err(error) => {
                    opline!(
                        "seller node hook job_id={job_id}: delivery review size check refused ({error}); nothing delivered"
                    );
                    self.hook_refused(job_id, &offer.buyer_pubkey, &workdir)
                        .await;
                    return;
                }
            }
        }
        let metadata = hook_exec_metadata(label, model, wall_ms);
        let seller_pubkey = self.seller_pubkey.to_hex();
        let record = session_job.then(|| crate::seller_node::store::SessionRecord {
            job_id: job_id.to_owned(),
            buyer_pubkey: offer.buyer_pubkey.clone(),
            container: String::new(),
            holder: None,
            holder_started_at: None,
            image_id: String::new(),
            orchestrator_version: String::new(),
            acp_session_id: None,
            harness: label.to_owned(),
            model: model.map(str::to_owned),
            turn: 1,
            last_turn_at: u64::try_from(now_unix()).unwrap_or(0),
            disk_bytes: 0,
            state: crate::session::SessionState::Parked,
            proxy_host: None,
            base_oid: None,
            holder_egress_dev: None,
            holder_classifier: None,
            holder_proxy_ports: None,
            kind: crate::session::SessionKind::Hook,
        });
        let delivered = self
            .deliver_inline_with(
                job_id,
                offer,
                &seller_pubkey,
                stored_creq,
                answer,
                &metadata,
                delivered_status,
                record.as_ref(),
            )
            .await;
        if delivered && session_job {
            opline!(
                "seller node session job_id={job_id}: hook session parked after turn 1 ({label})"
            );
            return;
        }
        // Delivered single-turn, or failed by `deliver_inline_with`: terminal, so the staged answer
        // goes. A failure arm that leaves the job live (it can still be re-delivered) keeps it (§7.1).
        self.finish_hook_job(job_id, &workdir);
    }

    /// One gated `job` call of a hook on a blocking task (§5.1), tagged `<invocation>/<attempt>`: the
    /// group is journaled before the gate releases the hook, and forgotten once the runner has killed
    /// and reaped it. The stderr tail
    /// goes to the seller log.
    pub(super) async fn run_hook_call(
        &self,
        job_id: &str,
        argv: &[String],
        event: Vec<u8>,
        workdir: &std::path::Path,
        cutoff: std::time::Instant,
        invocation: &str,
        attempt: u32,
    ) -> Result<hook::RunReport, String> {
        let (argv_owned, dir) = (argv.to_vec(), workdir.to_path_buf());
        let (store, inv) = (self.node.store().clone(), invocation.to_owned());
        // The call's MAXPLAYER_HOOK_RUN tag: what proves a stale group ours once its leader is gone.
        let tag = hook::run_tag(invocation, attempt);
        let report = tokio::task::spawn_blocking(move || {
            let report = hook::run_gated(&argv_owned, &event, &dir, cutoff, &tag, &mut |started| {
                store
                    .record_hook_group(&inv, started.pgid, started.start.as_deref(), now_unix())
                    .map_err(|e| e.to_string())
            });
            let _ = store.clear_hook_group(&inv);
            report
        })
        .await
        .map_err(|error| error.to_string())?;
        if !report.stderr_tail.trim().is_empty() {
            opline!(
                "seller node hook job_id={job_id} stderr tail: {}",
                report.stderr_tail.trim().replace('\n', " | ")
            );
        }
        Ok(report)
    }

    /// `delivery_failed`, no strike: the hook answered honestly but nothing deliverable came of it.
    async fn hook_refused(&self, job_id: &str, buyer: &str, workdir: &std::path::Path) {
        self.hook_refused_with(job_id, buyer, workdir, HOOK_DELIVERY_REFUSED_FEEDBACK)
            .await;
    }

    /// [`Self::hook_refused`] with a specific reason (an over-long answer names the limit and its
    /// size; a declined one quotes the hook, [`hook_declined_feedback`]).
    async fn hook_refused_with(
        &self,
        job_id: &str,
        buyer: &str,
        workdir: &std::path::Path,
        feedback: &str,
    ) {
        self.fail_job_with_feedback(job_id, buyer, ReasonCode::DeliveryFailed, feedback, None)
            .await;
        self.finish_hook_job(job_id, workdir);
    }

    /// The end of one hook call: its per-job directory goes; its staged answer and run record go too
    /// once the job is terminal (§6, §7.1).
    fn finish_hook_job(&self, job_id: &str, workdir: &std::path::Path) {
        let _ = std::fs::remove_dir_all(workdir);
        clear_terminal_hook_state(self.node.store(), self.node.home(), job_id);
    }

    /// Create the per-job directory (0700) and, for a private job with input files, re-materialize
    /// the pinned, pre-claim-verified baseline into `<dir>/inputs` (§6). Returns the inputs path.
    pub(super) fn prepare_hook_dir(
        &self,
        job_id: &str,
        workdir: &std::path::Path,
    ) -> Result<Option<std::path::PathBuf>, String> {
        std::fs::create_dir_all(workdir).map_err(|e| format!("job dir: {e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(workdir, std::fs::Permissions::from_mode(0o700))
                .map_err(|e| format!("job dir permissions: {e}"))?;
        }
        let execution = crate::seller_node::privacy::execution(self.node.home(), &self.seller_pubkey.to_hex(), job_id)
            .map_err(|e| format!("private selection: {e}"))?;
        let Some((cache, oid)) = execution.and_then(|e| e.baseline) else {
            return Ok(None);
        };
        let dest = workdir.join("inputs");
        let suffix = random_nonce_hex().map_err(|e| format!("staging name: {e}"))?;
        let staging = workdir.join(format!(".inputs-{}", &suffix[..16.min(suffix.len())]));
        let result = materialize_baseline(&cache, &oid, &staging);
        if let Err(error) = result {
            let _ = std::fs::remove_dir_all(&staging);
            return Err(error);
        }
        if dest.exists() {
            std::fs::remove_dir_all(&dest).map_err(|e| format!("previous inputs: {e}"))?;
        }
        std::fs::rename(&staging, &dest).map_err(|e| format!("inputs publish: {e}"))?;
        Ok(Some(dest))
    }
}

/// Stop hook groups a previous daemon journaled and may have left running (§5.1): every one at boot
/// (`only = None`), or just `only`'s before it is re-driven. Each is verified before any signal
/// ([`hook::reap_stale_group`]). A group shown stopped or gone has its journal entry cleared; an
/// unresolved one KEEPS it, so its invocation is not run again and its directory is kept.
/// Returns whether every group in scope was resolved (false also when the journal is unreadable).
pub(super) fn reap_journaled_groups(store: &crate::seller_node::store::SellerStore, only: Option<&str>) -> bool {
    let groups = match store.journaled_hook_groups(only) {
        Ok(groups) => groups,
        Err(error) => {
            opline!("seller node hook: could not read journaled hook groups ({error})");
            return false;
        }
    };
    let mut resolved = true;
    for group in groups {
        // A row that names no usable group is kept (its invocation is not re-run) and does not
        // stop the others from being reaped (codex #1403 r2).
        let crate::seller_node::store::JournaledHookGroup { invocation, attempt, pgid, start } = match group {
            Ok(group) => group,
            Err(error) => {
                opline!("seller node hook: {error}; it is kept and not re-run");
                resolved = false;
                continue;
            }
        };
        let tag = hook::run_tag(&invocation, attempt);
        match hook::reap_stale_group(pgid, start.as_deref(), Some(&tag)) {
            hook::StaleReap::Killed => {
                opline!("seller node hook: stopped the hook group {pgid} an earlier run left for {invocation}")
            }
            hook::StaleReap::Gone => {}
            hook::StaleReap::Unresolved(why) => {
                opline!(
                    "seller node hook: hook group {pgid} for {invocation} is not resolved ({why}); it is not re-run and its directory is kept until it is (check `ps -g {pgid}`)"
                );
                resolved = false;
                continue;
            }
        }
        if let Err(error) = store.clear_hook_group(&invocation) {
            opline!("seller node hook: could not clear the journal of {invocation} ({error})");
            resolved = false;
        }
    }
    resolved
}

/// [`reap_journaled_groups`] for every invocation of `job_id` (a session's turns share one
/// directory): `true` only when none of its groups is still journaled afterwards.
pub(super) fn reap_journaled_groups_of_job(store: &crate::seller_node::store::SellerStore, job_id: &str) -> bool {
    let invocations = match store.journaled_hook_invocations(job_id) {
        Ok(invocations) => invocations,
        Err(error) => {
            opline!("seller node hook job_id={job_id}: could not read journaled hook groups ({error})");
            return false;
        }
    };
    let mut resolved = true;
    for invocation in invocations {
        resolved &= reap_journaled_groups(store, Some(&invocation));
    }
    resolved && matches!(store.hook_group_journaled(job_id), Ok(false))
}

/// Drop a job's hook state (staged answer, run record, per-job directory) if the job is terminal.
/// A live job keeps its staged answer: it may still be re-delivered (§7.1). The directory goes
/// FIRST and the rows only once it is gone: the rows are how a later boot finds a directory that a
/// crash or a failed removal left behind. A job with no hook state is not touched (another seat
/// kind's directory is not ours to remove). Returns whether cleared.
pub(super) fn clear_terminal_hook_state(
    store: &crate::seller_node::store::SellerStore,
    home: &MaxplayerHome,
    job_id: &str,
) -> bool {
    use crate::seller_node::store::JobState;
    if !matches!(store.has_hook_state(job_id), Ok(true)) {
        return false;
    }
    // A group that is still journaled may still run in the directory: keep everything until it is
    // resolved (§5.1).
    if !matches!(store.hook_group_journaled(job_id), Ok(false)) {
        return false;
    }
    if !matches!(store.job_state(job_id), Ok(Some(JobState::Delivered | JobState::Paid | JobState::Failed))) {
        return false;
    }
    // A delivered turn 1 of a live hook session keeps its directory and staged outcomes for the next
    // turn; the session's end clears them (§8.3). An unreadable session row keeps them too.
    match store.session(job_id) {
        Ok(Some(session)) if session.state.is_live() => return false,
        Err(_) => return false,
        _ => {}
    }
    match std::fs::remove_dir_all(job_workdir(home, job_id)) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            opline!("seller node hook job_id={job_id}: job directory not removed ({error}); its hook state is kept and retried at the next start");
            return false;
        }
    }
    store.clear_hook_outcomes(job_id).is_ok()
}

/// Boot reconciliation: hook state a crash left behind for jobs that have since become terminal.
pub(super) fn reconcile_terminal_hook_state(store: &crate::seller_node::store::SellerStore, home: &MaxplayerHome) {
    let Ok(jobs) = store.hook_job_ids() else { return };
    let cleared = jobs.iter().filter(|job| clear_terminal_hook_state(store, home, job)).count();
    if cleared > 0 {
        opline!("seller node hook: cleared leftover hook state of {cleared} finished job(s)");
    }
}

/// Interval-ping bookkeeping for one hook entry (§9).
#[derive(Debug, Default, Clone)]
pub(super) struct PingTrack {
    pub last_started: Option<std::time::Instant>,
    pub in_flight: bool,
    pub consecutive_failures: u32,
    /// The roster revision the streak was counted at: a streak never crosses a drop or restore.
    pub revision: u64,
}

/// Two consecutive failed interval pings fault a hook (a single blip does not).
pub(super) const INTERVAL_PING_FAILURES_TO_FAULT: u32 = 2;

/// Fold one finished interval ping into its entry's streak. A ping that started before the entry
/// was dropped or restored, or that ends while it is dropped (`stale`), neither counts nor resets;
/// a streak from an earlier revision of the entry never carries over. Returns whether the streak
/// now faults the entry.
pub(super) fn record_interval_ping(track: &mut PingTrack, revision: u64, stale: bool, passed: bool) -> bool {
    track.in_flight = false;
    if stale {
        return false;
    }
    if track.revision != revision {
        track.revision = revision;
        track.consecutive_failures = 0;
    }
    if passed {
        track.consecutive_failures = 0;
        return false;
    }
    track.consecutive_failures += 1;
    track.consecutive_failures >= INTERVAL_PING_FAILURES_TO_FAULT
}

impl SellerNodeRunner {
    /// A dropped hook entry's due re-probe is a `restore` ping, off the loop. A pass restores it
    /// (with the roster's backoff and strike history); a failure re-faults it.
    pub(super) fn start_hook_restore_ping(
        &self,
        harness: usize,
        argv: Vec<String>,
        roster: Arc<LiveRoster>,
    ) {
        let cwd = self.node.home().root.clone();
        tokio::task::spawn_local(async move {
            let label = roster.label(harness).unwrap_or_else(|| "<hook>".to_owned());
            let result = tokio::task::spawn_blocking(move || {
                hook::ping(&argv, &cwd, hook::PingReason::Restore)
            })
            .await
            .unwrap_or_else(|error| Err(format!("ping task failed: {error}")));
            match result {
                Ok(()) => {
                    if roster.restore_if_probing(harness) {
                        opline!("seller node hook RESTORED {label}: restore ping passed");
                    } else {
                        opline!("seller node hook {label}: restore ping passed but a newer strike landed meanwhile; staying dropped");
                    }
                }
                Err(reason) => {
                    let state = roster.fault(harness, Fault::Unproven, std::time::Instant::now());
                    opline!("seller node hook restore ping FAILED {label}: {reason} — {}", state.reason());
                }
            }
        });
    }

    /// Ping every SERVING hook entry once per heartbeat interval (whether or not beats are
    /// published), off the loop. Two consecutive failures fault it; a pass never restores (only a
    /// `restore` ping does). A result is applied only if the entry is still serving, so a stale
    /// ping cannot strike an entry a job already dropped.
    pub(super) fn start_hook_interval_pings(&self) {
        let interval = std::time::Duration::from_secs(
            crate::heartbeat::resolve_interval_secs(&self.node.home().config.seller_heartbeat).max(30),
        );
        let now = std::time::Instant::now();
        for index in 0..self.agents.entry_count() {
            let Some(entry) = self.agents.entry(index) else { continue };
            if !entry.kind.is_hook() || self.agents.unavailable(index).is_some() {
                continue;
            }
            {
                let mut pings = self.hook_pings.lock().expect("hook pings");
                let track = pings.entry(index).or_default();
                let due = track.last_started.is_none_or(|t| now.duration_since(t) >= interval);
                if track.in_flight || !due {
                    continue;
                }
                track.in_flight = true;
                track.last_started = Some(now);
            }
            let revision = self.agents.revision(index);
            let (roster, pings, cwd) = (Arc::clone(&self.agents), Arc::clone(&self.hook_pings), self.node.home().root.clone());
            let argv = entry.argv.clone();
            let label = entry.name.clone().unwrap_or_else(|| "<hook>".to_owned());
            tokio::task::spawn_local(async move {
                let result = tokio::task::spawn_blocking(move || {
                    hook::ping(&argv, &cwd, hook::PingReason::Interval)
                })
                .await
                .unwrap_or_else(|error| Err(format!("ping task failed: {error}")));
                // A verdict from before a drop or restore of this entry (or for an entry dropped now)
                // is stale: it neither counts nor faults (§9 races).
                let stale = roster.revision(index) != revision || roster.unavailable(index).is_some();
                let fault_now = {
                    let mut pings = pings.lock().expect("hook pings");
                    record_interval_ping(pings.entry(index).or_default(), revision, stale, result.is_ok())
                };
                if let Err(reason) = result {
                    let applied = if fault_now {
                        roster.fault_if_unchanged(index, revision, Fault::Unproven, std::time::Instant::now())
                    } else {
                        None
                    };
                    if let Some(state) = applied {
                        pings.lock().expect("hook pings").entry(index).or_default().consecutive_failures = 0;
                        opline!("seller node hook {label} DROPPED after failed interval pings: {reason} — {}", state.reason());
                    } else if stale || fault_now {
                        opline!("seller node hook {label} interval ping failed ({reason}); the entry changed meanwhile, so it does not count");
                    } else {
                        opline!("seller node hook {label} interval ping failed ({reason})");
                    }
                }
            });
        }
    }
}

/// The result's exec metadata for a hook: the entry label as harness, `usage_transport=hook`, the
/// configured (self-reported) model when set, and the daemon-measured wall time.
pub(super) fn hook_exec_metadata(label: &str, model: Option<&str>, wall_ms: u64) -> Vec<gateway::TagSpec> {
    let wall = wall_ms.to_string();
    let mut tags = vec![
        gateway::TagSpec::new(["harness", label]),
        gateway::TagSpec::new(["usage_transport", "hook"]),
        gateway::TagSpec::new(["metadata_trust", "seller-claimed"]),
        gateway::TagSpec::new(["wall_time", wall.as_str(), "ms"]),
    ];
    if let Some(model) = model {
        tags.push(gateway::TagSpec::new(["model", model]));
    }
    tags
}

/// Write the files of the verified `input-baseline` commit in the bare `cache` into a FRESH
/// `dest` (refused if it exists): regular blobs only, every path validated, 0700 dirs, 0600 files,
/// no exec bit, `O_NOFOLLOW` + create-new. The cache was verified against the signed manifest
/// before the claim; its objects are re-checked here.
pub(super) fn materialize_baseline(
    cache: &std::path::Path,
    oid: &str,
    dest: &std::path::Path,
) -> Result<(), String> {
    let repo = git2::Repository::open_bare(cache).map_err(|_| "input cache unavailable".to_owned())?;
    crate::private_content::repositories::check_objects(&repo).map_err(|e| e.to_string())?;
    let commit = git2::Oid::from_str(oid)
        .and_then(|oid| repo.find_commit(oid))
        .map_err(|_| "input baseline missing".to_owned())?;
    let tree = commit.tree().map_err(|_| "input tree unavailable".to_owned())?;
    make_private_dir(dest)?;
    write_tree(&repo, &tree, dest, "")
}

fn make_private_dir(path: &std::path::Path) -> Result<(), String> {
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path).map_err(|e| format!("{}: {e}", path.display()))
}

fn write_tree(repo: &git2::Repository, tree: &git2::Tree<'_>, dir: &std::path::Path, prefix: &str) -> Result<(), String> {
    use std::io::Write;
    for entry in tree.iter() {
        let name = entry.name().map_err(|_| "non-UTF-8 input path".to_owned())?;
        let rel = if prefix.is_empty() { name.to_owned() } else { format!("{prefix}/{name}") };
        crate::private_content::validate_path(&rel).map_err(|e| format!("{rel}: {e}"))?;
        let target = dir.join(name);
        match (entry.kind(), entry.filemode()) {
            (Some(git2::ObjectType::Tree), _) => {
                make_private_dir(&target)?;
                let sub = repo.find_tree(entry.id()).map_err(|_| format!("{rel}: tree unavailable"))?;
                write_tree(repo, &sub, &target, &rel)?;
            }
            (Some(git2::ObjectType::Blob), 0o100644 | 0o100755) => {
                let blob = repo.find_blob(entry.id()).map_err(|_| format!("{rel}: blob unavailable"))?;
                let mut options = std::fs::OpenOptions::new();
                options.write(true).create_new(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
                }
                let mut file = options.open(&target).map_err(|e| format!("{rel}: {e}"))?;
                file.write_all(blob.content()).map_err(|e| format!("{rel}: {e}"))?;
            }
            _ => return Err(format!("{rel}: not a regular file")),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A blank (or only-invisible) hook reason leaves the static text alone; a real one follows it.
    #[test]
    fn a_declined_turn_one_feedback_is_the_static_text_then_the_hooks_reason() {
        for blank in ["", " \n\t", "\u{200b}\u{202e}"] {
            assert_eq!(
                hook_declined_feedback(blank),
                HOOK_DELIVERY_REFUSED_FEEDBACK,
                "{blank:?}"
            );
        }
        assert_eq!(
            hook_declined_feedback("needs\nfiles"),
            format!("{HOOK_DELIVERY_REFUSED_FEEDBACK}; the seller's hook said: needs files")
        );
    }

    fn baseline(entries: &[(&str, &[u8], i32)]) -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().expect("tmp");
        let repo = git2::Repository::init_bare(dir.path()).expect("bare");
        let mut index = git2::Index::new().expect("index");
        for (path, bytes, mode) in entries {
            let id = repo.blob(bytes).expect("blob");
            index
                .add(&git2::IndexEntry {
                    ctime: git2::IndexTime::new(0, 0),
                    mtime: git2::IndexTime::new(0, 0),
                    dev: 0,
                    ino: 0,
                    mode: *mode as u32,
                    uid: 0,
                    gid: 0,
                    file_size: bytes.len() as u32,
                    id,
                    flags: 0,
                    flags_extended: 0,
                    path: path.as_bytes().to_vec(),
                })
                .expect("add");
        }
        let tree = repo.find_tree(index.write_tree_to(&repo).expect("tree")).expect("tree");
        let sig = git2::Signature::new("t", "t@t", &git2::Time::new(0, 0)).expect("sig");
        let oid = repo.commit(None, &sig, &sig, "b", &tree, &[]).expect("commit");
        (dir, oid.to_string())
    }

    /// codex #1403 r2: a journal row that names no usable group is kept and reported, and neither
    /// blocks the re-drive of another invocation nor stops the valid rows from being reaped.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_bad_journal_row_does_not_block_the_others() {
        use std::os::unix::process::CommandExt;
        let dir = tempfile::tempdir().expect("tmp");
        let store = crate::seller_node::store::SellerStore::open(dir.path().join("seller.sqlite")).expect("open");
        assert_eq!(store.begin_hook_attempt("job-0bad", "job-0bad", 1).expect("begin"), Some(1));
        store.record_hook_group("job-0bad", 4242, None, 1).expect("record");
        store.execute_for_test("UPDATE hook_runs SET pgid = -5 WHERE invocation = 'job-0bad'");
        let ended = || {
            let mut child = std::process::Command::new("true").process_group(0).spawn().expect("spawn");
            let pgid = child.id();
            child.wait().expect("wait");
            pgid
        };
        assert_eq!(store.begin_hook_attempt("job-a", "job-a", 1).expect("begin"), Some(1));
        store.record_hook_group("job-a", ended(), None, 1).expect("record");
        assert_eq!(store.begin_hook_attempt("job-b", "job-b", 1).expect("begin"), Some(1));
        store.record_hook_group("job-b", ended(), None, 1).expect("record");
        assert!(reap_journaled_groups(&store, Some("job-a")), "the re-drive of another invocation is not blocked");
        assert!(!store.hook_group_journaled("job-a").expect("journal"));
        assert!(!reap_journaled_groups(&store, None), "a bad row is not resolved");
        assert!(!store.hook_group_journaled("job-b").expect("journal"), "the valid row was still reaped");
        assert!(store.hook_group_journaled("job-0bad").expect("journal"), "the bad row is kept");
    }

    /// codex r1 #3: the daemon died after the hook started and before it staged an answer; the
    /// hook is still running. The next boot (or the re-drive) must stop it before anything runs
    /// the invocation again, and forget it.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_hook_left_running_by_a_dead_daemon_is_reaped_from_the_journal() {
        use std::os::unix::process::CommandExt;
        let dir = tempfile::tempdir().expect("tmp");
        let store = crate::seller_node::store::SellerStore::open(dir.path().join("seller.sqlite")).expect("open");
        let mut orphan = std::process::Command::new("sh")
            .args(["-c", "sleep 30"])
            .process_group(0)
            .spawn()
            .expect("spawn");
        assert_eq!(store.begin_hook_attempt("job-x", "job-x", 1).expect("begin"), Some(1));
        let start = crate::hook::process_identity(orphan.id());
        store.record_hook_group("job-x", orphan.id(), start.as_deref(), 2).expect("record");
        // Another invocation's group is not touched by a targeted reap.
        reap_journaled_groups(&store, Some("job-other"));
        assert!(orphan.try_wait().expect("try_wait").is_none());
        assert!(reap_journaled_groups(&store, None));
        // Killed and reaped by the recovery itself (it is this test's own child).
        assert!(orphan.try_wait().map_or(true, |status| status.is_some_and(|s| s.code().is_none())), "the orphan was killed");
        assert!(store.journaled_hook_groups(None).expect("list").is_empty(), "its journal entry is cleared");
        assert_eq!(store.begin_hook_attempt("job-x", "job-x", 3).expect("begin"), Some(2), "the re-drive is attempt 2");
    }

    /// The daemon died, then the hook's leader exited, but a worker it started is still running in
    /// the group. The worker inherited the call's `MAXPLAYER_HOOK_RUN` (the journaled invocation and
    /// attempt), so the re-drive proves it ours, stops it and runs the next attempt instead of
    /// waiting for the deadline.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_worker_left_by_a_dead_daemon_and_an_exited_leader_is_reaped_by_its_run_tag() {
        use std::os::unix::process::CommandExt;
        let dir = tempfile::tempdir().expect("tmp");
        let store = crate::seller_node::store::SellerStore::open(dir.path().join("seller.sqlite")).expect("open");
        assert_eq!(store.begin_hook_attempt("job-y", "job-y", 1).expect("begin"), Some(1));
        let worker_pid = dir.path().join("worker.pid");
        let mut leader = std::process::Command::new("sh")
            .args(["-c", &format!("sleep 30 & echo $! > '{}'; exit 0", worker_pid.display())])
            .env(crate::hook::HOOK_RUN_ENV, crate::hook::run_tag("job-y", 1))
            .process_group(0)
            .spawn()
            .expect("spawn");
        let pgid = leader.id();
        let identity = crate::hook::process_identity(pgid);
        store.record_hook_group("job-y", pgid, identity.as_deref(), 2).expect("record");
        let _ = leader.wait();
        std::thread::sleep(std::time::Duration::from_millis(100));

        assert!(reap_journaled_groups(&store, Some("job-y")), "resolved by the tag");
        assert!(store.journaled_hook_groups(None).expect("list").is_empty(), "its journal entry is cleared");
        let worker = std::fs::read_to_string(&worker_pid).expect("pid");
        let stat = std::fs::read_to_string(format!("/proc/{}/stat", worker.trim())).unwrap_or_default();
        let state = stat.rsplit_once(')').map(|(_, rest)| rest.trim_start().chars().next());
        assert!(stat.is_empty() || state == Some(Some('Z')), "the tagged worker was stopped: {stat}");
        assert_eq!(store.begin_hook_attempt("job-y", "job-y", 3).expect("begin"), Some(2), "the re-drive is attempt 2");
    }

    /// codex r2 #8: a directory that cannot be removed keeps the job's hook rows (the only way a
    /// later boot finds it); once it can be removed, boot reconciliation clears both.
    #[cfg(unix)]
    #[test]
    fn a_job_directory_that_cannot_be_removed_keeps_its_hook_rows() {
        use crate::seller_node::store::JobState;
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: geteuid has no preconditions and cannot fail.
        if unsafe { libc::geteuid() } == 0 {
            return; // root removes it regardless of the mode
        }
        let dir = tempfile::tempdir().expect("tmp");
        let home = crate::home::bootstrap(dir.path()).expect("home");
        let store = crate::seller_node::store::SellerStore::open(dir.path().join("seller.sqlite")).expect("open");
        assert_eq!(store.begin_hook_attempt("job-d", "job-d", 1).expect("begin"), Some(1));
        store.insert_job_for_test("job-d", JobState::Failed);
        let workdir = job_workdir(&home, "job-d");
        let locked = workdir.join("inputs");
        std::fs::create_dir_all(&locked).expect("dir");
        std::fs::write(locked.join("f"), b"x").expect("file");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o500)).expect("chmod");

        assert!(!clear_terminal_hook_state(&store, &home, "job-d"), "the directory could not go");
        assert_eq!(store.hook_job_ids().expect("ids"), vec!["job-d".to_owned()], "its rows stay so a boot finds it");

        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).expect("chmod");
        reconcile_terminal_hook_state(&store, &home);
        assert!(store.hook_job_ids().expect("ids").is_empty());
        assert!(!workdir.exists());
    }

    /// codex r2 #8: a job without hook state is never touched (its directory belongs to another
    /// seat kind).
    #[test]
    fn a_job_without_hook_state_keeps_its_directory() {
        use crate::seller_node::store::JobState;
        let dir = tempfile::tempdir().expect("tmp");
        let home = crate::home::bootstrap(dir.path()).expect("home");
        let store = crate::seller_node::store::SellerStore::open(dir.path().join("seller.sqlite")).expect("open");
        store.insert_job_for_test("job-acp", JobState::Failed);
        let workdir = job_workdir(&home, "job-acp");
        std::fs::create_dir_all(&workdir).expect("dir");
        assert!(!clear_terminal_hook_state(&store, &home, "job-acp"));
        assert!(workdir.exists());
    }

    /// codex r2 #2: a journaled group whose stop cannot be established (here: its leader is gone and
    /// the process left in the group carries no run tag, so it cannot be proven ours) keeps its journal entry,
    /// blocks the next attempt and keeps the job's hook state, even once the job is terminal. When
    /// the group is empty it resolves and the re-drive proceeds.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_unresolved_stale_group_blocks_the_re_drive_and_keeps_its_state() {
        use crate::seller_node::store::JobState;
        use std::os::unix::process::CommandExt;
        let dir = tempfile::tempdir().expect("tmp");
        let home = crate::home::bootstrap(dir.path()).expect("home");
        let store = crate::seller_node::store::SellerStore::open(dir.path().join("seller.sqlite")).expect("open");
        let mut leader = std::process::Command::new("sh")
            .args(["-c", "sleep 30 & exit 0"])
            .process_group(0)
            .spawn()
            .expect("spawn");
        let pgid = leader.id();
        assert_eq!(store.begin_hook_attempt("job-u", "job-u", 1).expect("begin"), Some(1));
        let identity = crate::hook::process_identity(pgid);
        store.record_hook_group("job-u", pgid, identity.as_deref(), 2).expect("record");
        let _ = leader.wait();
        let workdir = job_workdir(&home, "job-u");
        std::fs::create_dir_all(&workdir).expect("dir");

        assert!(!reap_journaled_groups(&store, Some("job-u")), "unresolved");
        assert_eq!(store.journaled_hook_groups(None).expect("list").len(), 1, "the journal entry is kept");
        assert_eq!(store.begin_hook_attempt("job-u", "job-u", 3).expect("begin"), None, "no new attempt while it is journaled");
        store.insert_job_for_test("job-u", JobState::Failed);
        assert!(!clear_terminal_hook_state(&store, &home, "job-u"), "terminal, but the group may still run there");
        assert!(workdir.exists());

        // SAFETY: test cleanup of the group this test created.
        unsafe { libc::kill(-(pgid as libc::pid_t), libc::SIGKILL) };
        let by = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !reap_journaled_groups(&store, Some("job-u")) && std::time::Instant::now() < by {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(store.journaled_hook_groups(None).expect("list").is_empty(), "resolved once the group is empty");
        assert_eq!(store.begin_hook_attempt("job-u", "job-u", 4).expect("begin"), Some(2));
        assert!(clear_terminal_hook_state(&store, &home, "job-u"));
        assert!(!workdir.exists());
    }

    /// codex r1 #12: hook state goes once the job is terminal (delivered, paid or failed, including
    /// a refusal), and is kept while the job is live and could still re-deliver its staged answer.
    /// Boot reconciliation clears what a crash left behind.
    #[test]
    fn hook_state_is_cleared_for_terminal_jobs_only_and_on_boot() {
        use crate::seller_node::store::{HookOutcomeRow, JobState};
        let dir = tempfile::tempdir().expect("tmp");
        let home = crate::home::bootstrap(dir.path()).expect("home");
        let store = crate::seller_node::store::SellerStore::open(dir.path().join("seller.sqlite")).expect("open");
        let stage = |job: &str| {
            store.begin_hook_attempt(job, job, 1).expect("begin");
            store
                .stage_hook_outcome(
                    &HookOutcomeRow {
                        invocation: job.to_owned(),
                        job_id: job.to_owned(),
                        turn: 1,
                        status: "done".into(),
                        answer: "a".into(),
                        wall_time_ms: 1,
                    },
                    1,
                )
                .expect("stage");
            std::fs::create_dir_all(job_workdir(&home, job)).expect("workdir");
        };
        for (job, state) in [
            ("job-live", JobState::Executing),
            ("job-failed", JobState::Failed),
            ("job-delivered", JobState::Delivered),
        ] {
            store.insert_job_for_test(job, state);
            stage(job);
        }
        assert!(!clear_terminal_hook_state(&store, &home, "job-live"), "a live job keeps its staged answer");
        assert!(store.hook_outcome("job-live").expect("read").is_some());
        reconcile_terminal_hook_state(&store, &home);
        assert_eq!(store.hook_job_ids().expect("ids"), vec!["job-live".to_owned()]);
        assert!(!job_workdir(&home, "job-failed").exists());
        assert!(!job_workdir(&home, "job-delivered").exists());
        assert!(job_workdir(&home, "job-live").exists());
    }

    #[test]
    fn baseline_files_land_private_and_non_executable() {
        use std::os::unix::fs::PermissionsExt;
        let (cache, oid) = baseline(&[("brief.txt", b"hello", 0o100644), ("sub/run.sh", b"#!", 0o100755)]);
        let out = tempfile::tempdir().expect("tmp");
        let dest = out.path().join("inputs");
        materialize_baseline(cache.path(), &oid, &dest).expect("materialize");
        assert_eq!(std::fs::read(dest.join("brief.txt")).unwrap(), b"hello");
        for f in ["brief.txt", "sub/run.sh"] {
            let mode = std::fs::metadata(dest.join(f)).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "{f}");
        }
        assert!(materialize_baseline(cache.path(), &oid, &dest).is_err(), "an existing destination is refused");
    }

    #[test]
    fn a_symlink_in_the_baseline_is_refused() {
        let (cache, oid) = baseline(&[("link", b"/etc/passwd", 0o120000)]);
        let out = tempfile::tempdir().expect("tmp");
        assert!(materialize_baseline(cache.path(), &oid, &out.path().join("inputs")).is_err());
    }

    /// codex r2 #7: a failure from an earlier revision of the entry never seeds the next streak, and
    /// a stale verdict changes nothing.
    #[test]
    fn interval_ping_streaks_do_not_cross_a_drop_or_restore() {
        let mut track = PingTrack::default();
        assert!(!record_interval_ping(&mut track, 0, false, false));
        assert_eq!(track.consecutive_failures, 1);
        // Dropped and restored (revision 2) before the next ping: a fresh streak.
        assert!(!record_interval_ping(&mut track, 2, false, false), "one failure at the new revision does not fault");
        assert!(record_interval_ping(&mut track, 2, false, false), "two at the same revision do");
        // A stale verdict neither counts nor resets.
        let mut track = PingTrack { consecutive_failures: 1, revision: 4, ..Default::default() };
        assert!(!record_interval_ping(&mut track, 4, true, false));
        assert_eq!(track.consecutive_failures, 1);
        assert!(!track.in_flight);
    }

    #[test]
    fn hook_metadata_names_the_entry_and_its_configured_model() {
        let tags = hook_exec_metadata("my-hook", Some("m1"), 42);
        let flat: Vec<Vec<String>> = tags.iter().map(|t| t.0.clone()).collect();
        assert!(flat.contains(&vec!["harness".into(), "my-hook".into()]));
        assert!(flat.contains(&vec!["usage_transport".into(), "hook".into()]));
        assert!(flat.contains(&vec!["model".into(), "m1".into()]));
        assert!(flat.contains(&vec!["wall_time".into(), "42".into(), "ms".into()]));
    }
}
