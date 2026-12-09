//! Read-only recovery probe. Publication still observes and fences the exact
//! retained source and reserves/verifies its export through the normal owner.
use super::*;

pub(crate) async fn check(state: &AppState, project: Uuid) -> Result<(), AppError> {
    let _permit = source_permit().await?;
    let binding = crate::project_bindings::current(state, project).await?;
    let policy = state
        .config
        .profiled_execution
        .as_ref()
        .and_then(|c| c.project_policy_record(project).ok())
        .ok_or(Failure(SourceFailure::PolicyChanged))?;
    if !binding.binding.enabled || !policy.enabled {
        return Err(Failure(SourceFailure::BindingUnverified));
    }
    let repository = Repository {
        id: binding.binding.repository_id,
        generation: binding.binding.repository_binding_generation,
    };
    let shown = read(state, repository, "repo.show", json!({})).await?;
    if aq_delivery::source_checks::repository_identity(&shown, repository.id, repository.generation)
        .is_none()
    {
        return Err(Failure(SourceFailure::BindingUnverified));
    }
    let hex = match &policy.source {
        SourceSelection::Immutable { object } => object.hex.clone(),
        SourceSelection::NamedRef { reference } => {
            let observed = read(
                state,
                repository,
                "repo.observation",
                json!({"refs":[reference],"max_age_ms":0}),
            )
            .await?;
            let now = (state.clock)().timestamp_millis().max(1) as u64;
            aq_delivery::source_checks::resolve_ref(
                &observed,
                reference.as_str(),
                repository.generation,
                now,
            )
            .ok_or(Failure(SourceFailure::InvalidObservation))?
        }
    };
    let inspected = read(
        state,
        repository,
        "inspect",
        json!({"oid":{"algorithm":"sha1","hex":hex}}),
    )
    .await?;
    if !aq_delivery::source_checks::commit_matches(&inspected, &hex) {
        return Err(Failure(SourceFailure::CommitMismatch));
    }
    if matches!(policy.source, SourceSelection::Immutable { .. }) {
        let retained = read(
            state,
            repository,
            "retention.inspect",
            json!({"handle_id":policy.retention_handle,"limit":1}),
        )
        .await?;
        if !aq_delivery::source_checks::retention_holds(
            &retained,
            policy.retention_handle,
            repository,
            &hex,
        ) {
            return Err(Failure(SourceFailure::RetainedObjectMismatch));
        }
    }
    // A changed binding cannot clear the observation of its predecessor.
    let latest = crate::project_bindings::current(state, project).await?;
    if latest.revision != binding.revision {
        return Err(Failure(SourceFailure::BindingChanged));
    }
    Ok(())
}
