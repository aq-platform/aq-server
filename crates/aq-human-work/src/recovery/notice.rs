//! Advice for a recorded attempt blocker. The supervisor and the Work
//! projection use these names. Only the attempt owner changes authority.
use aq_machine_control::{failed_checkpoint::Gap, holds};

#[derive(Clone, Copy)]
pub struct Action {
    pub owner: &'static str,
    pub name: &'static str,
    pub request: &'static str,
}

pub fn inspect_handoff(status: &str) -> bool {
    matches!(status, "receipt_still_missing" | "digest_mismatch")
}

pub fn action(blocker: &str, delivery: bool) -> Option<Action> {
    let (owner, name, request) = match blocker {
        "replacement_effects_unreconciled" | "failed_checkpoint_effects_outstanding"
            if !delivery =>
        {
            (
                "aq_worker",
                "reconcile_worker_effects",
                "Ask the worker to inspect the original retained workspace and reconcile the attempt's outstanding operations against their receipts.",
            )
        }
        "replacement_effects_unreconciled"
        | "failed_checkpoint_effects_outstanding"
        | "replacement_delivery_effects_pending"
        | "failed_checkpoint_delivery_recorded" => (
            "delivery_playbook",
            "reconcile_delivery_effects",
            "Ask delivery to reconcile the original publication and operation receipts for this result.",
        ),
        aq_machine_control::fresh::HOLD => (
            "project_supervisor",
            "review_project_revision",
            "Check the current project binding against the original source and delivery evidence. Reconcile existing work first. A fresh start requires an explicit decision under the new binding. Never reuse old approval.",
        ),
        aq_machine_control::fresh::HANDOFF_HOLD => (
            "project_supervisor",
            "start_handoff_fresh",
            "The handed-off attempt ended without saved work that can become its successor's base, so AQ does not start the successor. Read task.work for the predecessor and the handoff reason. If the work should continue, use task.retry with fresh=true (an explicit decision): the next attempt starts from the project's current source and the lost work is not recovered. Never restart from the original base without that decision.",
        ),
        "missed_source_handoff" => (
            "project_supervisor",
            "inspect_source_handoff",
            "Check worker.receipt_recovery.show for the exact assignment. If recovery completed (including already_complete) or refused with digest_mismatch, read attempt.source_handoff.show now. Compare the current report, digests and Git heads. A completed recovery can still lack a receipt for unchanged work. Resolve verified source with attempt.source_handoff.dispose only when authorized and eligible. It can release the claim. Use no_changes for verified unchanged work or retained_source for a verified retained head after digest_mismatch. Otherwise recover the missing evidence. Preserve the branch, report and any pending owner decision. This notice does not authorize retry or abandonment.",
        ),
        "source_unavailable" => (
            "project_supervisor",
            "inspect_unavailable_source",
            "Source custody was not established within the reconcile window. Inspect the stopped result and resolve its protected effects or owner gates before explicitly abandoning the old lineage; do not reuse unproven partial work.",
        ),
        "replacement_prior_execution_uncertain" => (
            "aq_worker",
            "verify_stop",
            "Ask the worker to verify the original execution and recover its stop receipt.",
        ),
        "replacement_source_retention_unknown" => (
            "aq_worker",
            "verify_retained_source",
            "Ask the worker to locate the original retained workspace and verify its source receipt.",
        ),
        "replacement_lineage_history_unknown" => (
            "aq_operator",
            "recover_attempt_history",
            "Recover the unavailable original attempt history.",
        ),
        "owner_retry_evidence_wait_expired" => (
            "project_supervisor",
            "inspect_retry_evidence",
            "Inspect the stopped result, retained workspace and operation receipts to identify the missing proof.",
        ),
        // Task 0890c907-cb15-4970-91bc-20261210e734: the wait is the result's publication.
        "replacement_publication_redispatch_pending" | "replacement_publication_unreachable" => (
            "project_supervisor",
            "inspect_publication",
            "Inspect the result's publication with result.publication.show. When its target is reachable, result.publication.redispatch queues it again; an owner retry of this attempt starts a new one instead.",
        ),
        "delivery_policy_held" => (
            "project_supervisor",
            "review_delivery_policy",
            "Review task.work, the retained result and any decisions. Reconcile any existing publication or repair first. For a stopped failure with verified saved work and a clear way forward, use task.retry within existing authority and budgets. Verify pickup with attempt.activity. Respect cancellation and provider safeguards. Escalate only the specific missing evidence or authority.",
        ),
        code if holds::is_budget_hold(code) => (
            "project_supervisor",
            "inspect_retry_exhaustion",
            "Review the exhausted retry budget and the latest evidence for this attempt. If a further retry is warranted, obtain an explicit retry decision for this failure.",
        ),
        code => {
            let gap = Gap::from_code(code)?;
            let (owner, name, request) = gap.explain();
            (owner, name, request)
        }
    };
    Some(Action {
        owner,
        name,
        request,
    })
}

#[cfg(test)]
mod tests {
    use super::action;

    #[test]
    fn policy_review_points_to_retained_work_without_granting_a_retry() {
        let policy = action("delivery_policy_held", false).unwrap();
        assert_eq!(policy.owner, "project_supervisor");
        assert_eq!(policy.name, "review_delivery_policy");
        assert!(policy.request.contains("task.retry"));
        for blocker in [
            "missed_source_handoff",
            "replacement_effects_unreconciled",
            "replacement_delivery_effects_pending",
        ] {
            assert!(
                !action(blocker, false)
                    .unwrap()
                    .request
                    .contains("task.retry")
            );
        }
    }
}
