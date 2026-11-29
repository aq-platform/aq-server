//! The Graph revision a playbook completion expects. A result is made against
//! its task's content, not its scheduling metadata: an owner's priority or
//! route edit while the result is in delivery moves the Graph version, and
//! must not strand the result with `graph_version_conflict`. A genuine content
//! edit (title, body, acceptance criteria, dependencies) still keeps the
//! attempt's pinned version, which Graph then refuses as before.
use super::*;
use aq_admission::{Digest, TaskRevision};

/// The attempt's retained startup projection of its task, if it can be read.
/// The caller rolls `tx` back after this read: a failed read only leaves the
/// pinned revision.
pub(super) async fn retained_context(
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

/// The current revision of `pinned`'s task when only its scheduling metadata
/// moved since the attempt started, else `pinned`. Read outside every lock;
/// the completion's compare-and-set on the returned version fences a content
/// edit that lands after this read.
pub(super) async fn expected_revision(
    state: &AppState,
    pinned: &TaskRevision,
    original: Option<&Value>,
) -> TaskRevision {
    let rebased = async {
        let rt = state.agent_access.as_deref()?;
        let original = original?;
        let read = rt.scheduling_context_latest(pinned, state.clock.as_ref());
        let current = tokio::time::timeout(std::time::Duration::from_secs(3), read)
            .await
            .ok()?
            .ok()?;
        aq_profiled_state::task_content::rebased(pinned, original, &current)
    }
    .await;
    if let Some(current) = &rebased {
        tracing::info!(task = %pinned.task_id, pinned = pinned.version, current = current.version,
            "only scheduling metadata changed since the attempt started; completing at the current Graph version");
    }
    rebased.unwrap_or_else(|| pinned.clone())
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
