use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Execution {
    pub operation_id: Uuid,
    pub project_id: Uuid,
    #[schemars(regex(pattern = "^[1-9][0-9]{0,18}$"))]
    pub expected_version: String,
}

/// `task.retry`: rerunnable delivery holds return a delivery_rerun receipt. Verified
/// source conflicts, or an owner reason overriding an exhausted lineage retry budget,
/// release a replacement from the retained task branch head to integrate current main.
/// A source conflict is verified when delivery recorded a pull request conflict for the
/// held result, or when a retry with an owner reason or `source_conflict` finds that the
/// held result's retained head uses a migration number the latest synced main already
/// took. Such a retry releases one integration replacement whatever delivery held the
/// result for (returns_exhausted, publish_conflict, a policy hold), keeps the result, its
/// pull request and supervisor queue holds, keeps the delivery return count, and names the
/// conflict in its receipts (`source_conflict`, `source_conflict_main`).
/// The owner releases a settled attempt for a replacement attempt. With `fresh`
/// the task instead starts from the project's current pinned source under the current binding,
/// a first attempt rather than a replacement; only for a task held by
/// `replacement_project_revision_changed`. `enqueue` explicitly authorizes delivery
/// after a supervisor dequeue, once this retry is confirmed.
#[derive(Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TaskRetry {
    pub operation_id: Uuid,
    pub project_id: Uuid,
    #[schemars(regex(pattern = "^[1-9][0-9]{0,18}$"))]
    pub expected_version: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fresh: bool,
    /// Explicitly allow delivery to enqueue after a recorded supervisor dequeue.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub enqueue: bool,
    /// Assert that the held result's retained head conflicts with current main. The retry
    /// verifies it against the latest synced main and refuses with
    /// `source_conflict_unverifiable` or `source_conflict_not_found` instead of rerunning
    /// delivery when it cannot.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub source_conflict: bool,
}

/// `task.activate`: a draft task becomes schedulable.
#[derive(Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TaskActivate {
    pub operation_id: Uuid,
    pub project_id: Uuid,
    #[schemars(regex(pattern = "^[1-9][0-9]{0,18}$"))]
    pub expected_version: String,
}

/// `task.activate.subtree`: make the root task's draft descendants schedulable.
#[derive(Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TaskActivateSubtree {
    pub operation_id: Uuid,
    pub project_id: Uuid,
    #[schemars(regex(pattern = "^[1-9][0-9]{0,18}$"))]
    pub expected_version: String,
}

/// `task.complete`: the owner closes an active task by hand. The reason is
/// the action's own `reason`, which this kind requires.
#[derive(Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TaskComplete {
    pub operation_id: Uuid,
    pub project_id: Uuid,
    #[schemars(regex(pattern = "^[1-9][0-9]{0,18}$"))]
    pub expected_version: String,
}

/// `task.reopen`: reopen a completed or canceled task. Recovery of an
/// attempted task additionally pins its confirmed, unretained result.
#[derive(Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TaskReopen {
    pub operation_id: Uuid,
    pub project_id: Uuid,
    #[schemars(regex(pattern = "^[1-9][0-9]{0,18}$"))]
    pub expected_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unretained_result_id: Option<Uuid>,
}

#[derive(Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TaskDelete {
    pub operation_id: Uuid,
    pub project_id: Uuid,
    #[schemars(regex(pattern = "^[1-9][0-9]{0,18}$"))]
    pub expected_version: String,
}
