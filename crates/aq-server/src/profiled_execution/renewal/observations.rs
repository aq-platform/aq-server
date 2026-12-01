//! Genuinely new bounded current owner reads; no original receipt is retimed.
use super::{now, pinned::Pinned, private_read};
use crate::{
    AppState,
    error::AppError,
    profiled_execution::{context_projection, source},
    project_bindings::domain::{EligibilityRequest, FrozenProjectBinding},
    source_retention::profiled_base::{self, RetentionObservation},
};
use aq_admission::Digest;
use serde_json::Value;
pub struct Task {
    pub response_digest: Digest,
    pub observed_at_ms: u64,
    pub received_at_ms: u64,
    pub expires_at_ms: u64,
}
pub struct Observed {
    pub binding: FrozenProjectBinding,
    pub task: Task,
    pub source: RetentionObservation,
    pub file: private_read::Fingerprint,
    pub file_started_at_ms: u64,
    pub file_received_at_ms: u64,
}
fn unavailable() -> AppError {
    AppError::UpdatesUnavailable("current execution owner observation unavailable".into())
}
fn changed() -> AppError {
    AppError::Conflict("pinned task or source inputs changed".into())
}
fn root(context: &Value, task: uuid::Uuid) -> Result<&Value, AppError> {
    context["nodes"]
        .as_array()
        .and_then(|nodes| nodes.iter().find(|node| node["id"] == task.to_string()))
        .ok_or_else(changed)
}
fn canonical(value: &Value) -> Result<Vec<u8>, AppError> {
    let mut value = value.clone();
    value.sort_all_objects();
    serde_json::to_vec(&value).map_err(|_| AppError::Internal)
}
fn profile(reference: &aq_admission::ArtifactRef, kind: &str) -> Result<String, AppError> {
    reference
        .id
        .as_str()
        .strip_prefix(&format!("{kind}:"))
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(changed)
}
fn worker_node(p: &Pinned) -> Result<uuid::Uuid, AppError> {
    match p.selection.target {
        aq_selection::ExecutionTarget::Worker { node_id, .. } => Ok(node_id),
        _ => Err(changed()),
    }
}
/// The allowed project environment the held choice runs in, by id or id@version.
fn held_environment(p: &Pinned) -> Result<String, AppError> {
    let environment = &p.selection.choice.environment;
    let versioned = format!(
        "{}@{}",
        environment.id.as_str(),
        environment.version.as_str()
    );
    let allowed = &p.project.binding.allowed_environments;
    allowed
        .iter()
        .find(|e| e.as_str() == environment.id.as_str() || **e == versioned)
        .cloned()
        .ok_or_else(changed)
}
async fn binding(state: &AppState, p: &Pinned) -> Result<FrozenProjectBinding, AppError> {
    // The attempt stays on the role snapshot it launched with (spec 0014
    // §7.1): a document saved since does not change what it runs as.
    let request = EligibilityRequest {
        expected_project_revision: p.spec.project_revision,
        node_id: worker_node(p)?,
        environment: held_environment(p)?,
        role: profile(&p.offer.manifest.agent_profile, "role")?,
        intelligence_profile: profile(&p.offer.manifest.intelligence_profile, "intelligence")?,
        execution_profile: profile(&p.offer.manifest.execution_profile, "execution")?,
        snapshot_digest: p.selection.role_snapshot_digest.as_str().to_owned(),
    };
    let project = p.selection.lineage.project_id;
    let result =
        crate::project_bindings::check_execution_eligibility(state, project, &request).await?;
    if result.eligible {
        return result.frozen_binding.ok_or_else(changed);
    }
    let unavailable_now = result.reasons.iter().any(|r| r.contains("unavailable"));
    Err(if unavailable_now {
        unavailable()
    } else {
        changed()
    })
}
async fn task(state: &AppState, p: &Pinned) -> Result<Task, AppError> {
    let graph = state.agent_access.as_ref().ok_or_else(unavailable)?;
    let current = graph
        .scheduling_context_current(&p.spec.task, 0, 1_048_576, state)
        .await
        .map_err(|error| match error {
            crate::agent_access::scheduling::SchedulingReadError::Unavailable => unavailable(),
            _ => changed(),
        })?;
    let permissions = p
        .offer
        .manifest
        .permissions
        .effective
        .iter()
        .map(|scope| aq_session_api::Permission {
            operation: scope.operation.as_str().into(),
            scope_reference: scope.resource.as_str().into(),
        })
        .collect::<Vec<_>>();
    let projected = context_projection::project(
        &current,
        p.selection.lineage.project_id,
        p.spec.source.repository_id,
        p.selection.lineage.workspace_id,
        &permissions,
        now(state)?,
    )
    .map_err(|_| changed())?;
    if canonical(root(&projected.context, p.spec.task.task_id)?)?
        != canonical(root(&p.context, p.spec.task.task_id)?)?
    {
        return Err(changed());
    }
    Ok(Task {
        response_digest: serde_json::from_value(serde_json::json!(current.stamp.response_digest))
            .map_err(|_| changed())?,
        observed_at_ms: current.stamp.requested_at_ms,
        received_at_ms: current.stamp.received_at_ms,
        expires_at_ms: current.stamp.expires_at_ms,
    })
}
async fn private_material(
    state: &AppState,
    p: &Pinned,
) -> Result<(private_read::Fingerprint, u64, u64), AppError> {
    let started = now(state)?;
    let registry = state.config.intelligence.clone().ok_or_else(unavailable)?;
    let node = worker_node(p)?;
    let source = crate::profiled_execution::login_refresh::lease_source(
        &state.store.pool,
        &registry,
        &p.material,
    )
    .await?;
    let fingerprint = private_read::verify(registry, p.material.clone(), node, source).await?;
    let received = now(state)?;
    if received < started || received >= started.checked_add(2000).ok_or_else(unavailable)? {
        return Err(unavailable());
    }
    Ok((fingerprint, started, received))
}
async fn retained_source(state: &AppState, p: &Pinned) -> Result<RetentionObservation, AppError> {
    let identity = source::repository_identity(
        state,
        p.spec.source.repository_id,
        p.spec.source.repository_binding_generation,
    )
    .await?;
    if identity != p.source.token().request().logical_identity {
        return Err(changed());
    }
    profiled_base::inspect_retained_for_execution(state, p.source.token(), p.source.fact()).await
}
pub async fn collect(state: &AppState, p: &Pinned) -> Result<Observed, AppError> {
    let (binding, task, source, (file, file_started_at_ms, file_received_at_ms)) = tokio::try_join!(
        binding(state, p),
        task(state, p),
        retained_source(state, p),
        private_material(state, p)
    )?;
    Ok(Observed {
        binding,
        task,
        source,
        file,
        file_started_at_ms,
        file_received_at_ms,
    })
}
impl Observed {
    pub fn ceiling(&self) -> Result<u64, AppError> {
        Ok(self
            .binding
            .binding_observation
            .expires_at_ms
            .min(self.task.expires_at_ms)
            .min(self.source.expires_at_ms()))
    }
    /// `time` is after every observation and inside every observed lifetime.
    pub fn fresh_at(&self, time: u64) -> Result<(), AppError> {
        let observed = [
            self.binding.binding_observation.observed_at_ms,
            self.task.received_at_ms,
            self.source.observed_at_ms(),
            self.file_received_at_ms,
        ];
        let file_deadline = self.file_started_at_ms.checked_add(2000);
        if observed.iter().any(|at| time < *at)
            || time >= file_deadline.ok_or_else(unavailable)?
            || time >= self.ceiling()?
        {
            return Err(unavailable());
        }
        Ok(())
    }
}
