//! Summaries of the action kinds that have no catalog entry. An `ActionKind`
//! declares its kind, grant and target in aq-server; what it does is said
//! here, where discovery reads it. Add a line when an action kind is added
//! (`commands::every_command_has_its_own_summary` names a missing one).

/// The summary an action kind gets until it has a line in [`action_summary`].
pub const PLACEHOLDER_SUMMARY: &str = "Dashboard action (protocol/dashboard-actions/v1)";

pub fn action_summary(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "task.milestone.set" => {
            "Set or clear a task milestone and its required image or video captures"
        }
        "comment.revise" => {
            "Add a corrected revision to a result comment (earlier revisions are kept)"
        }
        "decision.resolve" => {
            "Resolve a review decision: approve or reject its subject, with an optional comment"
        }
        "epic.retirement.register" => {
            "Register an epic flag and adopt its blocked draft cleanup tasks"
        }
        "epic.retirement.restore" => {
            "Restore a registration's deleted closure gate at its verified revision"
        }
        "epic.retirement.decide" => {
            "Approve vetted revisions or request changes; approval releases the cleanup task"
        }
        "epic.retirement.evidence" => {
            "Record a cleanup merge, ordinary build or integrated check for an approved epic"
        }
        "epic.retirement.close" => {
            "Close an approved epic after its cleanup, ordinary builds and integrated check"
        }
        "feedback.link" => "Link a result comment thread to an existing task",
        "feedback.task_create" => "Create a task from a result comment thread",
        "knowledge.author" => "Create an unverified knowledge record in a project",
        "knowledge.correct" => "Edit a knowledge record's title, body, labels or content type",
        "knowledge.restore" => "Restore a knowledge record to an earlier revision",
        "knowledge.retire" => "Retire a knowledge record, with a reason and an optional successor",
        "knowledge.verify" => {
            "Record a verified or disputed verdict on a knowledge record, with evidence"
        }
        "playbook.activation.activate" => {
            "Make an installed playbook artifact the active one on a binding"
        }
        "playbook.activation.rollback" => "Restore a binding's previous playbook activation",
        "playbook.run.cancel" => "Request cancellation of a playbook run",
        "playbook.run.start" => "Start a run of the active playbook on a binding",
        "question.answer" => "Answer an agent's question to the owner",
        "question.comment_decide" => {
            "Approve a checkpoint question, record requested changes or ask one clarifying question from the owner's exact Results comment revision"
        }
        "result.comment" => "Comment on a result revision",
        "result.evidence_waive" => "Waive a result's missing evidence, with a reason",
        "result.follow" => "Follow or unfollow a result",
        "session.message.send" => "Send a message to a running agent session's mailbox",
        "session.nudge" => {
            "Nudge a running agent session with a message, delivered at its next safe boundary"
        }
        "supervisor.message.send" => "Send a message to the supervisor conversation",
        "swarm.availability.set" => "Turn the owner's availability switch on or off",
        _ => return task_and_worker_summary(kind),
    })
}

fn task_and_worker_summary(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "task.activate" => "Make a draft task schedulable",
        "task.activate.subtree" => "Make a task’s draft descendants schedulable",
        "task.cancel" => "Cancel a task and stop any attempt holding it",
        "task.complete" => "Close an active task by hand, with a reason, when no attempt holds it",
        "task.delete" => "Delete a task and its relationships; its history is kept",
        "task.dependency.add" => {
            "Same-project dependency. Add a blocker while a stopped or finished attempt holds the task (including result_ready and replacement_facts_ready); the next admission waits. Use resume_held only to override an eligible limit hold. Non-confirmed reasons: task_held_by_attempt (running cross-project subject; blocking_refs names the attempt, settle_command attempt.cancel), version_mismatch, blocker_not_visible, project_disabled, busy, graph_rejected, dependency_conflict, invalid_dependency, operation_pending, effect_unknown, or the specific limit/safety hold code."
        }
        "task.dependency.cross_project.add" => {
            "Cross-project dependency. Add a blocker while a stopped or finished attempt holds the task (including result_ready and replacement_facts_ready); the next admission waits. Use resume_held only to override an eligible limit hold. Non-confirmed reasons: task_held_by_attempt (running cross-project subject; blocking_refs names the attempt, settle_command attempt.cancel), version_mismatch, blocker_not_visible, project_disabled, busy, graph_rejected, dependency_conflict, invalid_dependency, operation_pending, effect_unknown, or the specific limit/safety hold code."
        }
        "task.dependency.cross_project.remove" => {
            "Remove a cross-project blocking dependency from a task"
        }
        "task.dependency.remove" => "Remove a blocking dependency between two tasks",
        "task.parent.set" => {
            "Set, replace or clear an existing task's parent (a live, open task of the same project), with a reason"
        }
        "task.edit" => "Edit a task's title, body, acceptance criteria, labels or story points",
        "task.reopen" => {
            "Reopen an unattempted task, or recover a completed task by naming its unretained result and giving a reason"
        }
        "task.reprioritize" => "Set a task's priority (higher runs first)",
        "task.pause" => {
            "Pause a task, with a reason: no attempt of it starts until task.resume; a running attempt continues. Name what the pause waits for in until (a merge, a deploy or a task) whenever it waits for one: AQ then ends the pause by itself when that has happened"
        }
        "task.resume" => "End a task's pause, with a reason, so AQ offers it again",
        "task.retry" => {
            "Release a settled attempt for replacement from the retained task branch head to integrate current main for a verified source conflict or an owner retry with reason overriding an exhausted lineage retry budget; a held result whose retained head has a recorded pull request conflict, or a migration number the latest synced main already took (checked with an owner reason or source_conflict=true), gets one integration replacement whatever delivery held it for, keeping its pull request, queue holds and return count, with source_conflict receipts; source_conflict=true refuses with source_conflict_unverifiable or source_conflict_not_found when the conflict cannot be shown; rerunnable delivery holds return delivery_rerun and start no agent; with enqueue=true, explicitly allow delivery after a supervisor dequeue; with fresh, use current source after a changed binding or unpublished delivery. Local fast-forward recovery supplies the retained patch and original criteria to one integration attempt; that attempt records its own exact-head CI receipt with result.integration.submit, or result.integration.check records it"
        }
        "task.needs.set" => {
            "Set or clear a task’s environment capabilities before admission or after stopped work is reconciled"
        }
        "task.role.set" => {
            "Set or clear the role a task names, before any attempt of it has been granted"
        }
        "task.route.clear" => "Remove a task's owner route so routing decides its class again",
        "task.route.set" => {
            "Route a task to a class with optional ordered harness and provider preferences"
        }
        "thread.resolve" => {
            "Resolve a result comment thread, naming the follow-up revision and a reason"
        }
        "worker.drain" => "Stop a machine taking new work and let running attempts finish",
        "worker.revoke" => "Revoke every node of a machine (idempotent)",
        "worker.start" => "Let a machine take work again",
        "worker.stop" => "Stop a machine and hand off the attempts running on it",
        _ => return None,
    })
}
