//! Level-triggered review for gates which ordinary result repair cannot own.
//! The subject is deliberately distinct from a report ID. Reviewing a gate
//! cannot grant any of the command paths for that report.
use super::*;

const REVIEW: &str = "hold_review";

pub const RETRY_REVIEW: &str = "replacement_result_retry_required";
pub const DRAFT_REVIEW: &str = "reconciled_receipts_draft_dependency";

/// Distribute historical failures over five scans. Never sample an active
/// finding: missing an observation would look like a cleared dependency.
pub fn inspect_candidate(ledger: &Ledger, task: Uuid, reason: &str, now: u64) -> bool {
    !matches!(reason, DRAFT_REVIEW | RETRY_REVIEW)
        || task.as_u128() % 5 == u128::from(now / MINUTE % 5)
        || ledger.findings.values().any(|f| {
            f.cause.task == task
                && f.cause.state == reason
                && !matches!(f.status, Status::Resolved { .. })
        })
}

/// Shared identity for joining a digest to the same live review.
pub fn review_subject(project: Uuid, identity: Uuid, reason: &str) -> Uuid {
    Uuid::new_v5(
        &identity,
        format!("aq.hold-review/{project}/{reason}").as_bytes(),
    )
}

pub fn review(
    project: Uuid,
    task: Uuid,
    identity: Uuid,
    reason: String,
    since_ms: u64,
    evidence: String,
) -> Transition {
    let subject = review_subject(project, identity, &reason);
    Transition {
        project,
        task,
        subject,
        stage: Stage::Attempt,
        state: reason,
        mechanism: REVIEW.into(),
        since_ms,
        expected_by_ms: since_ms.saturating_add(30 * MINUTE),
        evidence: vec![evidence],
        facts: BTreeSet::new(),
    }
}

pub(super) fn applies(t: &Transition) -> bool {
    t.mechanism == REVIEW
}

fn action(reason: &str) -> &'static str {
    match reason {
        "merged_graph_version_conflict" => {
            "The merge is verified. Compare the approved task, current content and dependencies, and review the refused Graph completion with the project owner. Preserve the original operation. Do not retry the implementation or overwrite the new revision."
        }
        "merged_policy_review" => {
            "The merge is verified. Reconcile the existing decision and outstanding policy requirement against the exact merged revision. Preserve the claim and any owner gate. Do not enqueue or retry the implementation."
        }
        "replacement_project_revision_changed" => {
            "Compare the old and current project binding and reconcile the retained change. A fresh start needs a current decision."
        }
        "not_mergeable" | "delivery_admission_held" => {
            "Check the exact PR, checks, queue hold and merge receipt. Reconcile a landed result before proposing new work."
        }
        "environment_missing_capability"
        | "no_node_has_environment"
        | "hosted_workspace_capacity_unavailable"
        | "hosted_environment_identity_conflict"
        | "route_tool_unavailable" => {
            "Compare required tools with the project's permitted environments and current worker inventories. Distinguish busy capacity from a missing capability. Verify pickup when capacity returns."
        }
        "policy" | "delivery_policy_held" => {
            "Check result.detail and task.work for the blocker and any existing decision. Find a repair with task.list. Verify the fix before any authorized retry."
        }
        "owner_draft" | "supervisor_dequeued" | "owner_question_pending" => {
            "Review the current report and any existing decision. Apply a matching answer, or surface the exact outstanding review or missing evidence once."
        }
        RETRY_REVIEW => {
            "Inspect the retained result and existing PR. Verify protected delivery or resolve its checks first. A previous single-start approval cannot authorize another run."
        }
        DRAFT_REVIEW => {
            "Check worker.receipt_recovery.show for the exact assignment. The original receiver failure is historical. Check whether the draft still protects a separate owner decision or pending delivery. Preserve the gate until authorized, verify the current result and avoid a duplicate attempt or unnecessary worker restart."
        }
        "stall_quarantined" => {
            "Check the stopped attempt, terminal disposition, retained Git head and protected delivery evidence. Reconcile independently delivered work against the task criteria. Keep missing receipts explicit. A new attempt requires an owner decision."
        }
        "stopped_claim" => {
            "Recover stop, source and effect receipts from the original attempt. Verify delivery or the existing disposition before replacing it."
        }
        "publication_host_refused" | "publication_stuck" => {
            "Inspect the existing publication operation and target. Reconcile its receipt before considering redispatch."
        }
        _ => {
            "Inspect the current hold and evidence. Resolve the prerequisite or identify the specific decision required."
        }
    }
}

pub(super) fn advance(f: &mut Finding, t: &Transition, now: u64, out: &mut Vec<Effect>) {
    f.next_action = format!(
        "{} Preserve approval and retry limits. Confirm the task actually advances.",
        action(&t.state)
    );
    f.last_reviewed_at_ms = Some(now);
    f.next_check_ms = now.saturating_add(5 * MINUTE);
    // Give the project a review window even on first boot with old incidents.
    // Repeated polls, replayed timestamps and restarts never renew this window.
    if now >= f.opened_at_ms.saturating_add(30 * MINUTE) {
        f.status = Status::Escalated;
        f.owner = Actor::GlobalSupervisor;
        if f.escalations == 0 {
            f.escalations = 1;
            notify(
                f,
                f.owner,
                "hold still unresolved after project review",
                out,
            );
        }
    }
}

pub fn reviewing(f: &Finding) -> bool {
    f.cause.mechanism == REVIEW
}

// Removing a refusal is only the handoff. Require a new start or a terminal
// Graph observation even for a task that has no downstream waiters.
pub(super) fn pickup_verified(
    f: &mut Finding,
    obs: &Observation,
    policy: &Policy,
    out: &mut Vec<Effect>,
) -> bool {
    let task = f.cause.task;
    if obs.terminal.contains(&task)
        || obs.tasks.iter().any(|v| {
            v.task == task
                && v.project == f.cause.project
                && matches!(
                    v.state,
                    TaskState::Completed | TaskState::Canceled | TaskState::PickedUp
                )
        })
    {
        return true;
    }
    f.next_action =
        format!("verify a new start or terminal receipt for task {task} after the hold cleared");
    if obs.now_ms >= f.next_check_ms {
        f.next_check_ms = obs.now_ms.saturating_add(policy.pickup_ms);
        if f.reported_late.insert(task) {
            notify(f, f.owner, "hold cleared without verified pickup", out);
        }
    }
    false
}
