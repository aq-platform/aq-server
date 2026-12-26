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

/// `task.pause`: no attempt of the task starts until `task.resume`, or until the event
/// `until` names has happened.
#[derive(Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TaskPause {
    pub operation_id: Uuid,
    pub project_id: Uuid,
    #[schemars(regex(pattern = "^[1-9][0-9]{0,18}$"))]
    pub expected_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<Until>,
}

/// The merge, deploy or task a pause or a delivery hold waits for (self-repair R10). AQ ends
/// the pause or hold when it has happened. It names exactly one of `task_id`, `pull_request`
/// and `commit`: `task` waits for the task to close, `merge` for the task's or the numbered
/// pull request's merge, and `deploy` for that merge, or the commit, to run in the deployed
/// server. `project_id` is the project of the task or pull request (default: the held task's).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Until {
    pub on: UntilEvent,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 1_000_000_000))]
    pub pull_request: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(regex(pattern = "^[0-9a-f]{40}$"))]
    pub commit: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum UntilEvent {
    Merge,
    Deploy,
    Task,
}

impl Until {
    /// The stored form for a pause or hold of `held` in `project`, with the project filled in.
    /// None when it does not name exactly one thing its event can wait for, or names `held`.
    pub fn stored(&self, project: Uuid, held: Uuid) -> Option<serde_json::Value> {
        let named = [
            self.task_id.is_some(),
            self.pull_request.is_some(),
            self.commit.is_some(),
        ];
        let fits = match self.on {
            UntilEvent::Task => self.task_id.is_some(),
            UntilEvent::Merge => self.commit.is_none(),
            UntilEvent::Deploy => true,
        };
        let commit =
            |c: &String| c.len() == 40 && c.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
        if named.iter().filter(|n| **n).count() != 1
            || !fits
            || self.task_id == Some(held)
            || self
                .pull_request
                .is_some_and(|n| !(1..=1_000_000_000).contains(&n))
            || self.commit.as_ref().is_some_and(|c| !commit(c))
        {
            return None;
        }
        let mut stored = self.clone();
        stored.project_id.get_or_insert(project);
        serde_json::to_value(stored).ok()
    }
}

#[cfg(test)]
mod until_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn an_end_names_exactly_one_thing_its_event_can_wait_for() {
        let (project, held, other) = (Uuid::from_u128(1), Uuid::from_u128(2), Uuid::from_u128(3));
        let stored = |v: serde_json::Value| {
            serde_json::from_value::<Until>(v)
                .ok()
                .and_then(|u| u.stored(project, held))
        };
        assert_eq!(
            stored(json!({"on":"merge","pull_request":1089})),
            Some(json!({"on":"merge","project_id":project,"pull_request":1089}))
        );
        assert_eq!(
            stored(json!({"on":"deploy","project_id":other,"task_id":other})),
            Some(json!({"on":"deploy","project_id":other,"task_id":other}))
        );
        let sha = "a".repeat(40);
        assert!(stored(json!({"on":"deploy","commit":sha})).is_some());
        assert!(stored(json!({"on":"task","task_id":other})).is_some());
        for refused in [
            json!({"on":"task","pull_request":7}),
            json!({"on":"merge","commit":sha}),
            json!({"on":"merge"}),
            json!({"on":"merge","pull_request":7,"task_id":other}),
            json!({"on":"task","task_id":held}),
            json!({"on":"deploy","commit":"main"}),
            json!({"on":"merge","pull_request":0}),
            json!({"on":"timer","task_id":other}),
            json!({"on":"merge","pull_request":7,"after":"1h"}),
        ] {
            assert_eq!(stored(refused.clone()), None, "{refused}");
        }
    }
}
