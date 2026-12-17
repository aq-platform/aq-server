//! The Graph revision a playbook completion expects. A result is made against
//! its task's content, not its scheduling metadata: an owner's priority or
//! route edit while the result is in delivery moves the Graph version, and
//! must not strand the result with `graph_version_conflict`. A genuine content
//! edit keeps the pinned version. A verified merge can also wait for
//! prerequisites added during delivery without issuing a stale write.
use super::*;
use aq_admission::{Digest, TaskRevision};

/// The attempt's retained startup projection of its task, if it can be read.
/// The caller rolls `tx` back after this read: a failed read only leaves the
/// pinned revision.
pub(crate) async fn retained_context(
    tx: &mut Transaction<'_, Postgres>,
    r: &results::RecordedResult,
) -> Option<Value> {
    let pin = &r.spec.task_context;
    let artifact: Uuid = sqlx::query_scalar(
        "SELECT a.artifact_id FROM admission_artifacts a JOIN profiled_launch_artifacts l USING(artifact_id)
         WHERE l.attempt_id=$1 AND a.descriptor->'artifact'=$2 ORDER BY a.artifact_id LIMIT 1",
    )
    .bind(r.report.binding.attempt_id)
    .bind(serde_json::to_value(pin).ok()?)
    .fetch_optional(&mut **tx)
    .await
    .ok()??;
    let retained = crate::profiled_execution::artifacts::load_locked(tx, artifact)
        .await
        .ok()?;
    if retained.descriptor.artifact != *pin || Digest::of(&retained.bytes) != pin.digest {
        return None;
    }
    serde_json::from_slice(&retained.bytes).ok()
}

/// Read Graph outside all locks. None leaves a verified merge pending until
/// Graph confirms the added prerequisites. The eventual write still uses CAS.
pub(super) async fn expected_revision(
    state: &AppState,
    pinned: &TaskRevision,
    original: Option<&Value>,
    exact_merge: bool,
) -> Option<TaskRevision> {
    use crate::agent_access::scheduling::SchedulingReadError::Unavailable;
    use aq_profiled_state::task_content::{CompletionChange, completion_change};
    let Some((rt, original)) = state.agent_access.as_deref().zip(original) else {
        return Some(pinned.clone());
    };
    let read = rt.scheduling_context_latest(pinned, state);
    let current = match tokio::time::timeout(std::time::Duration::from_secs(3), read).await {
        Ok(Ok(current)) => current,
        Err(_) | Ok(Err(Unavailable)) if exact_merge => return None,
        _ => return Some(pinned.clone()),
    };
    match completion_change(pinned, original, &current) {
        Some(CompletionChange::Metadata) => {}
        Some(CompletionChange::AddedPrerequisites) if exact_merge => {
            match rt
                .scheduling_readiness_current(&current.revision, state.clock.as_ref())
                .await
            {
                Ok(blockers) if blockers.ready && blockers.total > 0 => {}
                Ok(_) | Err(Unavailable) => return None,
                Err(_) => return Some(pinned.clone()),
            }
        }
        _ => return Some(pinned.clone()),
    }
    tracing::info!(task = %pinned.task_id, pinned = pinned.version, current = current.revision.version,
        "completing unchanged work at the current Graph version");
    Some(current.revision)
}

/// `observed` when it is a later revision of the result's own task, else
/// the attempt's pinned revision.
pub(super) fn expected_for<'a>(
    r: &'a results::RecordedResult,
    observed: &'a TaskRevision,
) -> &'a TaskRevision {
    let pinned = &r.spec.task;
    let later = (observed.workspace_id, observed.task_id) == (pinned.workspace_id, pinned.task_id)
        && observed.version >= pinned.version
        && observed.content_revision >= pinned.content_revision;
    if later { observed } else { pinned }
}
