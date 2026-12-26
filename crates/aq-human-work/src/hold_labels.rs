//! Human-readable descriptions for readiness holds. Codes remain unchanged on the wire.
use serde_json::{Value, json};

/// Fixed text only: never interpolate a reason, identifier, or diagnostic into a label.
pub fn description(code: &str) -> (&'static str, &'static str) {
    match code {
        "lineage_retry_budget_exhausted"
        | "replacement_policy_retry_budget_exhausted"
        | "never_granted_retry_bound_exhausted"
        | "retained_integration_attempt_exhausted"
        | "returns_exhausted" => (
            "Retry limit reached",
            "The project owner can authorize another retry.",
        ),
        "lineage_cost_budget_exhausted" | "replacement_policy_time_budget_exhausted" => (
            "Work limit reached",
            "The project owner can authorize another retry.",
        ),
        "paused" => ("Task paused", "The hold ends when the task is resumed."),
        "hosted_workspace_capacity_unavailable" => (
            "Hosted workspace unavailable",
            "AQ retries when an eligible worker has workspace capacity.",
        ),
        "graph_version_conflict" => (
            "Task changed during work",
            "The hold ends when the result and current task version are reconciled.",
        ),
        "graph_completion_receipt_conflict" => (
            "Completion needs review",
            "The hold ends when the conflicting completion is resolved.",
        ),
        "owner_draft" | "owner_draft_pull_request" => (
            "Pull request is a draft",
            "Delivery resumes when the pull request is ready for review or closed.",
        ),
        "pr_branch_in_merge_queue" | "merge_queued" => (
            "Waiting in the merge queue",
            "Delivery continues when the pull request leaves the queue.",
        ),
        "awaiting_checks" => (
            "Waiting for checks",
            "Delivery continues when the required checks finish.",
        ),
        "stall_quarantined" | "harness_silence" => (
            "Attempt stopped making progress",
            "An authorized retry can proceed once the attempt has safely stopped and its work is retained.",
        ),
        "role_disabled" | "role_missing" => (
            "Task role unavailable",
            "The hold ends when the role is enabled or the task uses an available role.",
        ),
        "level_missing" => (
            "Task level unavailable",
            "The hold ends when the missing level is configured or the task uses an available level.",
        ),
        "no_node_has_environment"
        | "environment_missing_capability"
        | "environment_workers_ineligible"
        | "hosted_environment_identity_conflict" => (
            "No suitable workspace",
            "AQ retries when an eligible worker and the required environment are available.",
        ),
        "slot_resources_short" | "node_not_qualified" | "node_lacks_capability" => (
            "No suitable worker capacity",
            "AQ retries when an eligible worker has the required resources.",
        ),
        "attempt_finished_stop_unconfirmed" => (
            "Waiting for attempt to stop",
            "The hold ends after AQ verifies that the attempt has stopped and releases its claim.",
        ),
        "cancelled_attempt_holds_task" | "attempt_stopped_not_released" => (
            "Previous attempt still holds the task",
            "The hold ends when its result is settled, the task is retried, or the attempt is abandoned.",
        ),
        "result_ready_no_delivery_policy" => (
            "Delivery policy needed",
            "Delivery resumes when the project owner activates a delivery policy.",
        ),
        "result_ready" | "delivery_settlement_pending" => (
            "Result awaiting delivery",
            "The hold ends when delivery settles the result.",
        ),
        "publication_stuck" | "publication_refused" | "publish_conflict" => (
            "Publication needs attention",
            "The hold ends when the publication issue is resolved and delivery resumes.",
        ),
        "startup_over_limit" => (
            "Startup instructions are too large",
            "The hold ends when the instructions fit the configured limit.",
        ),
        "platform_text_missing" => (
            "Workspace instructions unavailable",
            "The hold ends when the required workspace instructions are configured.",
        ),
        "route_approval_missing" => (
            "Route needs approval",
            "The hold ends when the route is approved.",
        ),
        "route_tool_unavailable" | "node_opencode_route_unavailable" => (
            "Required tool unavailable",
            "AQ retries when a suitable worker provides the required tool.",
        ),
        "source_observation"
        | "handoff_saved_work_unavailable"
        | "retained_integration_source_unrecoverable"
        | "replacement_retained_source_unrecoverable"
        | "retained_integration_task_ref_unrecoverable" => (
            "Saved work unavailable",
            "The hold ends when the saved work is available or an authorized fresh retry starts.",
        ),
        "handoff_candidate_not_ready" => (
            "Previous work is not ready",
            "AQ retries when the previous work is ready for handoff.",
        ),
        "verification_result_unavailable" => (
            "Verification result unavailable",
            "AQ retries when the verification result is available.",
        ),
        "pull_request_head_unavailable" => (
            "Pull request update unavailable",
            "AQ retries when the pull request can be read.",
        ),
        "delivery_ancestry_wait" => (
            "Waiting for delivery history",
            "AQ retries when the delivery history is available.",
        ),
        "workspace_integrated_checks_required" => (
            "Integrated checks needed",
            "The hold ends when the required integrated checks pass.",
        ),
        "task_held" | "delivery_admission_held" | "supervisor_hold_followup" => (
            "Task held for review",
            "The hold ends when the responsible person resolves the issue.",
        ),
        "swarm_concurrency_limit_reached" => (
            "Worker limit reached",
            "AQ retries when capacity becomes available.",
        ),
        "provider_removed" | "swarm_intelligence_class_unavailable" => (
            "Required service unavailable",
            "AQ retries when the required service is available.",
        ),
        "harness_unavailable" => (
            "Execution environment unavailable",
            "AQ retries when an eligible worker provides the required environment.",
        ),
        "delivery_settlement_grant_required" => (
            "Delivery approval needed",
            "Delivery resumes when the required approval is granted.",
        ),
        "replacement_facts_pending" | "replacement_facts_ready" => (
            "Preparing a replacement",
            "The hold ends when AQ completes the replacement decision.",
        ),
        "graph_completion_identity_required" | "graph_completion_permission_required" => (
            "Completion access needed",
            "AQ retries completion when the required access is restored.",
        ),
        "graph_completion_receipt_pending" => (
            "Checking completion",
            "The hold ends when AQ reconciles the completion receipt.",
        ),
        "aq_merge_gate_withdrawal" => (
            "Merge needs attention",
            "Delivery resumes when the merge issue is resolved.",
        ),
        "owner_retry_pending" => (
            "Retry in progress",
            "The hold ends when AQ completes the retry decision.",
        ),
        "owner_retry_evidence_wait_expired" => (
            "Retry needs attention",
            "The hold ends when the missing retry evidence is resolved.",
        ),
        "owner_question_pending" => (
            "Waiting for an answer",
            "Work resumes when the question is answered.",
        ),
        "closure_does_not_prove_nonstart"
        | "closed_launch_settlement_pending"
        | "stopped_result_recovery_pending" => (
            "Recovering the previous attempt",
            "The hold ends when AQ reconciles the previous attempt.",
        ),
        "stopped_source_not_found" => (
            "Saved work was not found",
            "The hold ends when the saved work is recovered or the task is retried with authorization.",
        ),
        "launch_overdue" => (
            "Attempt did not start",
            "The hold ends when the attempt starts or its launch is reconciled.",
        ),
        "independent_delivery_pending"
        | "replacement_delivery_effects_pending"
        | "replacement_publication_redispatch_pending" => (
            "Delivery is finishing",
            "The hold ends when the pending delivery operation completes.",
        ),
        "replacement_project_revision_changed"
        | "replacement_after_unpublished_delivery_needs_new_source" => (
            "Project source changed",
            "An owner can authorize a fresh retry using the current project source.",
        ),
        "replacement_lineage_history_unknown" => (
            "Attempt history unavailable",
            "AQ can proceed when the attempt history is available.",
        ),
        "replacement_prior_execution_uncertain" | "retry_holder_node_offline_stop_not_proven" => (
            "Previous attempt may still be running",
            "The hold ends when AQ verifies that the previous attempt has stopped.",
        ),
        "replacement_effects_unreconciled" => (
            "Previous work is still settling",
            "The hold ends when the previous attempt's effects are reconciled.",
        ),
        "replacement_source_retention_unknown" => (
            "Saved work needs verification",
            "The hold ends when AQ verifies that the saved work is retained.",
        ),
        "replacement_predecessor_not_failed" => (
            "Previous attempt has not failed",
            "The hold ends when the previous attempt is settled or released.",
        ),
        "task_already_settled_accepted" => (
            "Result already accepted",
            "The hold ends when the task's claim is released.",
        ),
        "source_conflict_integration"
        | "source_conflict_unverifiable"
        | "source_conflict_not_found" => (
            "Source conflict needs review",
            "The hold ends when the source conflict is resolved or the result is reconciled.",
        ),
        "source_push_owed" => (
            "Saved changes need to be published",
            "The hold ends when the saved changes reach the task branch.",
        ),
        "lost_attempt_release_not_admitted" => (
            "Retry needs review",
            "The hold ends when the previous attempt can be safely released.",
        ),
        "retained_integration_task_ref_unavailable" => (
            "Saved work temporarily unavailable",
            "AQ can retry when the saved work is available.",
        ),
        "handoff_successor_stuck" | "replacement_successor_stuck" => (
            "Replacement cannot start yet",
            "AQ keeps trying until the replacement can start or the task is retired.",
        ),
        "route_class_unassigned" => (
            "Task route needs a profile",
            "The hold ends when a suitable profile is assigned or the task is routed again.",
        ),
        "delivery_policy_held" | "delivery_result_held" => (
            "Delivery needs review",
            "The hold ends when the delivery decision is resolved or a retry is authorized.",
        ),
        "replacement_publication_unreachable" => (
            "Publication service unavailable",
            "The hold ends when publication can be reached and delivery resumes.",
        ),
        "actorless_lineage" => (
            "Retry needs authorization",
            "An owner or supervisor can authorize a retry or request publication.",
        ),
        _ => (
            "Task needs attention",
            "The hold ends when its underlying issue is resolved.",
        ),
    }
}

/// Add fixed user-facing text without changing the machine-readable reason or diagnostics.
pub fn describe(reason: &mut Value) {
    let Some(code) = reason["hold_reason"]
        .as_str()
        .or_else(|| reason["code"].as_str())
    else {
        return;
    };
    let (label, ends) = description(code);
    reason["label"] = json!(label);
    reason["ends_when"] = json!(ends);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn schema_hold_codes_have_descriptions() {
        let schema: Value =
            serde_json::from_str(include_str!("../../../protocol/human-graph/v1/schema.json"))
                .unwrap();
        let definitions = &schema["components"]["schemas"];
        for name in [
            "HumanHoldReason",
            "HumanRoleHoldReason",
            "HumanLevelHoldReason",
            "HumanOfferRefusalReason",
            "HumanAdmissionWait",
            "HumanHarnessUnavailable",
            "HumanResultHoldReason",
            "HumanDeliveryHoldReason",
            "HumanMergeGateWithdrawalReason",
            "HumanOwnerRetryWait",
            "HumanOwnerQuestionWait",
            "HumanAttemptRecoveryWait",
            "HumanSupervisorFollowup",
        ] {
            let definition = &definitions[name];
            let mut variants = vec![definition];
            if let Some(items) = definition["oneOf"].as_array() {
                variants.extend(items);
            }
            for variant in variants {
                let code = &variant["properties"]["code"];
                let codes = code["enum"].as_array().cloned().unwrap_or_else(|| {
                    code["const"]
                        .as_str()
                        .map(|s| vec![json!(s)])
                        .unwrap_or_default()
                });
                for code in codes {
                    let code = code.as_str().unwrap();
                    let (label, ends) = description(code);
                    assert_ne!(label, "Task needs attention", "{name}: {code}");
                    assert!(
                        !label.is_empty() && !label.contains('_') && ends.ends_with('.'),
                        "{code}"
                    );
                }
            }
        }
    }
    #[test]
    fn hold_codes_have_safe_descriptions() {
        for code in [
            "lineage_retry_budget_exhausted",
            "independent_delivery_pending",
            "replacement_project_revision_changed",
            "replacement_after_unpublished_delivery_needs_new_source",
            "replacement_lineage_history_unknown",
            "replacement_prior_execution_uncertain",
            "replacement_effects_unreconciled",
            "replacement_source_retention_unknown",
            "replacement_predecessor_not_failed",
            "task_already_settled_accepted",
            "source_conflict_integration",
            "source_conflict_unverifiable",
            "source_conflict_not_found",
            "source_push_owed",
            "lost_attempt_release_not_admitted",
            "retained_integration_source_unrecoverable",
            "retained_integration_task_ref_unavailable",
            "retained_integration_task_ref_unrecoverable",
            "handoff_saved_work_unavailable",
            "handoff_successor_stuck",
            "replacement_successor_stuck",
            "replacement_retained_source_unrecoverable",
            "route_class_unassigned",
            "retry_holder_node_offline_stop_not_proven",
            "delivery_policy_held",
            "delivery_result_held",
            "replacement_delivery_effects_pending",
            "replacement_publication_redispatch_pending",
            "replacement_publication_unreachable",
            "actorless_lineage",
            "pr_branch_in_merge_queue",
            "hosted_workspace_capacity_unavailable",
            "graph_version_conflict",
            "paused",
            "role_disabled",
            "stall_quarantined",
            "merge_queued",
            "awaiting_checks",
        ] {
            let (label, ends) = description(code);
            assert_ne!(label, "Task needs attention", "{code}");
            assert!(!label.contains('_') && !label.is_empty(), "{code}");
            assert!(ends.ends_with('.'), "{code}");
        }
    }
}
