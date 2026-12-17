use super::{domain::*, *};
use crate::agent_access::WorkspaceVerificationError;
use aq_delivery::repository_onboarding::verification::{RepositoryVerification, verify_repository};
use aq_role_settings::refusals::SourceFailure;
use std::{sync::OnceLock, time::Duration};

use tokio::sync::Semaphore;
static READS: OnceLock<Semaphore> = OnceLock::new();

fn admission_reads() -> &'static Semaphore {
    READS.get_or_init(|| Semaphore::new(aq_machine_control::limits::current().source_reads))
}

pub(super) async fn observe(state: &AppState, binding: &ProjectBinding) -> BindingObservation {
    observe_with_gate(state, binding, admission_reads(), false)
        .await
        .0
}

pub(super) async fn observe_for_offer(
    state: &AppState,
    binding: &ProjectBinding,
) -> Result<BindingObservation> {
    let (observation, failure) = observe_with_gate(state, binding, admission_reads(), true).await;
    match failure {
        Some(reason) => Err(AppError::SourceObservation(reason)),
        None => Ok(observation),
    }
}

pub(super) async fn observe_execution(
    state: &AppState,
    binding: &ProjectBinding,
) -> BindingObservation {
    static EXECUTION_READS: OnceLock<Semaphore> = OnceLock::new();
    observe_with_gate(
        state,
        binding,
        EXECUTION_READS
            .get_or_init(|| Semaphore::new(aq_machine_control::limits::current().source_reads)),
        false,
    )
    .await
    .0
}
async fn observe_with_gate(
    state: &AppState,
    binding: &ProjectBinding,
    reads: &Semaphore,
    wait: bool,
) -> (BindingObservation, Option<SourceFailure>) {
    let permit = if wait {
        tokio::time::timeout(Duration::from_millis(200), reads.acquire())
            .await
            .ok()
            .and_then(std::result::Result::ok)
    } else {
        reads.try_acquire().ok()
    };
    let now = (state.clock)().timestamp_millis().max(1) as u64;
    let Some(_permit) = permit else {
        return (
            BindingObservation {
                repository_id: binding.repository_id,
                graph_workspace_id: binding.graph_workspace_id,
                repository_adapter_reference: binding.repository_adapter_reference.clone(),
                graph_adapter_reference: binding.graph_adapter_reference.clone(),
                repository: ExternalStatus::Unavailable,
                graph: ExternalStatus::Unavailable,
                repository_generation: None,
                observed_at_ms: now,
                expires_at_ms: now.saturating_add(30_000),
            },
            Some(SourceFailure::ReadContention),
        );
    };
    let git = async {
        match &state.source_retention {
            Some(rt) => {
                verify_repository(
                    &rt.config.git_socket,
                    binding.repository_id,
                    binding.repository_binding_generation,
                    binding.publication.as_ref().map(|p| p.target.as_str()),
                )
                .await
            }
            None => RepositoryVerification::Unreachable,
        }
    };
    let graph = async {
        match &state.agent_access {
            Some(rt) => rt.verify_workspace(binding.graph_workspace_id).await,
            None => Err(WorkspaceVerificationError::Unavailable),
        }
    };
    let (git, graph) = tokio::join!(git, graph);
    let failure = match git {
        RepositoryVerification::Unreachable => Some(SourceFailure::GitServiceUnavailable),
        RepositoryVerification::Stale(_) => Some(SourceFailure::BindingChanged),
        RepositoryVerification::Verified(_) => None,
        _ => Some(SourceFailure::BindingUnverified),
    };
    let (repository, generation) = match git {
        RepositoryVerification::Verified(g) => (ExternalStatus::Verified, Some(g)),
        RepositoryVerification::Absent => (ExternalStatus::Absent, None),
        RepositoryVerification::Stale(g) => (ExternalStatus::Stale, g),
        RepositoryVerification::Forbidden => (ExternalStatus::Forbidden, None),
        RepositoryVerification::Unsupported => (ExternalStatus::Unsupported, None),
        RepositoryVerification::Unavailable | RepositoryVerification::Unreachable => {
            (ExternalStatus::Unavailable, None)
        }
    };
    let graph = match graph {
        Ok(()) => ExternalStatus::Verified,
        Err(WorkspaceVerificationError::NotFound) => ExternalStatus::Absent,
        Err(WorkspaceVerificationError::Forbidden) => ExternalStatus::Forbidden,
        Err(WorkspaceVerificationError::Unavailable) => ExternalStatus::Unavailable,
    };
    // The observation age starts before either request, never after slow I/O.
    (
        BindingObservation {
            repository_id: binding.repository_id,
            graph_workspace_id: binding.graph_workspace_id,
            repository_adapter_reference: binding.repository_adapter_reference.clone(),
            graph_adapter_reference: binding.graph_adapter_reference.clone(),
            repository,
            graph,
            repository_generation: generation,
            observed_at_ms: now,
            expires_at_ms: now.saturating_add(30_000),
        },
        failure,
    )
}
