//! Advice for a recorded attempt blocker. The supervisor and the Work
//! projection use these names. Only the attempt owner changes authority.
use aq_machine_control::{failed_checkpoint::Gap, holds};

/// The recovery action of an unsettled stopped attempt's effects. The server
/// owns it; it replaced `reconcile_worker_effects`, which named a worker
/// submission that has no route.
pub const SETTLE_STOPPED_EFFECTS: &str = "settle_stopped_effects";

#[derive(Clone, Copy)]
pub struct Action {
    pub owner: &'static str,
    pub name: &'static str,
    pub request: &'static str,
}

pub fn action(blocker: &str, delivery: bool) -> Option<Action> {
    let (owner, name, request) = match blocker {
        "replacement_effects_unreconciled" | "failed_checkpoint_effects_outstanding"
            if !delivery =>
        {
            // Task 7d3c1e52: no worker route submits an effects receipt. The
            // server settles a stopped attempt from its own operation ledger and
            // aq-git custody (`profiled_execution::stopped_settlement`).
            (
                "aq_server",
                SETTLE_STOPPED_EFFECTS,
                "AQ settles the stopped attempt's effects from its operation ledger and its source custody from aq-git (task branch, merge into main or open pull request) on each reconcile pass. No worker receipt is needed. Read attempt.show for stopped_settlement and replacement.blockers: an operation still in flight finishes at its dispatch owner first, and a result that names pending effects waits for them.",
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
        aq_machine_control::fresh::SOURCE_HOLD => (
            "project_supervisor",
            "start_replacement_fresh",
            "The replacement's retained base commit is no longer held by its retention handle, and neither central aq-git nor the predecessor's task branch on the remote has it, so AQ cannot start the replacement on it. Use task.retry with fresh=true (an explicit decision): the next attempt starts from the project's current configured source and the receipt names the unrecoverable source.",
        ),
        "source_unavailable" => (
            "project_supervisor",
            "inspect_unavailable_source",
            "Source custody was not established within the reconcile window. Inspect the stopped result and resolve its protected effects or owner gates before explicitly abandoning the old lineage; do not reuse unproven partial work.",
        ),
        "replacement_prior_execution_uncertain" => (
            "aq_worker",
            "verify_stop",
            "Ask the worker to verify the original execution and recover its stop receipt. After a node reboot AQ proves the stop itself once the newer boot no longer reports the slot held and the slot was released (worker.slot.release); task.work stop_evidence and attempt.show stop_evidence name the exact missing evidence and the command that supplies it.",
        ),
        "replacement_source_retention_unknown" => (
            "aq_server",
            "verify_retained_source",
            "AQ reads the task branch in aq-git again on each pass to settle its source custody. Check that aq-git is reachable and the attempt's git grant names the branch.",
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

    /// Task 7d3c1e52: no worker route submits an effects receipt, so neither
    /// the effects nor the source custody of a stopped attempt names the worker.
    #[test]
    fn stopped_attempt_custody_is_owned_by_the_server() {
        for blocker in [
            "replacement_effects_unreconciled",
            "failed_checkpoint_effects_outstanding",
            "replacement_source_retention_unknown",
        ] {
            let advice = action(blocker, false).unwrap();
            assert_eq!(advice.owner, "aq_server", "{blocker}");
            assert!(!advice.request.contains("Ask the worker"), "{blocker}");
        }
        let effects = action("replacement_effects_unreconciled", false).unwrap();
        assert_eq!(effects.name, super::SETTLE_STOPPED_EFFECTS);
        assert!(effects.request.contains("aq-git"));
        // A pending delivery still owns its own effects.
        let delivery = action("replacement_effects_unreconciled", true).unwrap();
        assert_eq!(delivery.owner, "delivery_playbook");
    }

    #[test]
    fn policy_review_points_to_retained_work_without_granting_a_retry() {
        let policy = action("delivery_policy_held", false).unwrap();
        assert_eq!(policy.owner, "project_supervisor");
        assert_eq!(policy.name, "review_delivery_policy");
        assert!(policy.request.contains("task.retry"));
        for blocker in [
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
