//! Recover a policy-held workspace result from its recorded alternate merge.
use super::*;
use crate::{profiled_execution::settlement, task_workspace_delivery as workspaces};
use aq_delivery::{external_merge::Recorded, main_sync::MainSync};
use aq_playbook_domain::delivery_decisions::Settled;

#[derive(PartialEq, Eq)]
pub(crate) struct Basis {
    target: DeliveryTarget,
    pub(crate) merge: Recorded,
    pub(crate) main: MainSync,
    base: String,
}

async fn candidate(
    state: &AppState,
    tx: &mut Transaction<'_, Postgres>,
    id: &Identity,
) -> Result<bool> {
    let held = workspaces::policy_held_alternate(tx, id.report_id).await?;
    Ok(held && workspaces::has_scope(state, tx, id.attempt_id, id.project_id, id.task_id).await?)
}

async fn basis(
    tx: &mut Transaction<'_, Postgres>,
    id: &Identity,
    result: &RecordedResult,
    operation: Uuid,
) -> Result<Basis> {
    let project = crate::project_bindings::current_locked(tx, id.project_id).await?;
    let git = GitTarget {
        repository_id: id.repository_id,
        binding_generation: id.binding_generation,
    };
    if !project.binding.enabled
        || project.revision != result.spec.project_revision
        || project.binding.repository_id != git.repository_id
        || project.binding.repository_binding_generation != git.binding_generation
    {
        return Err(refused("the project's delivery binding changed"));
    }
    let target = aq_delivery::commands::onboarded_target(&mut **tx, id.project_id, git)
        .await
        .map_err(db)?
        .ok_or_else(|| refused("the project has no onboarded delivery target"))?;
    let merge = external_merge::replay(
        tx,
        (id.project_id, id.task_id, id.attempt_id, id.report_id),
        &target,
    )
    .await
    .map_err(error)?
    .filter(|merge| merge.operation_id == operation && merge.result_head == id.head)
    .ok_or_else(|| refused("the recorded merge differs from the current delivery target"))?;
    let scope = Scope::new(
        id.project_id,
        id.repository_id,
        id.binding_generation,
        &format!("refs/heads/{}", target.default_branch),
    );
    main_sync::lock_scope(tx, &scope).await.map_err(error)?;
    let main = main_sync::latest(&mut **tx, &scope)
        .await
        .map_err(error)?
        .ok_or_else(|| refused("the protected target branch has not been synced"))?;
    let base =
        aq_machine_control::lineage_base(tx, id.task_id, &result.spec.source.resolved_object.hex)
            .await?
            .ok_or_else(|| refused("the retained change's base is unknown"))?;
    Ok(Basis {
        target,
        merge,
        main,
        base,
    })
}

async fn verify(state: &AppState, id: &Identity, frozen: &Basis) -> Result<String> {
    let delivery = ServerDelivery::new(state.clone())
        .commands()
        .await
        .ok_or_else(|| AppError::UpdatesUnavailable("delivery is not configured".into()))?;
    let socket = &state
        .source_retention
        .as_ref()
        .ok_or_else(|| AppError::UpdatesUnavailable("central Git unavailable".into()))?
        .config
        .git_socket;
    let lineage = CentralLineage {
        socket,
        git: frozen.target.git.clone(),
    };
    let integration = aq_delivery::alternate_integration::observe(
        &delivery,
        &frozen.target,
        id,
        &frozen.base,
        &frozen.main.head,
        &lineage,
    )
    .await
    .map_err(|failure| match failure {
        aq_delivery::DeliveryError::InvalidInput(reason) => refused(reason),
        other => error(other),
    })?;
    if integration.evidence["pull_request"] != frozen.merge.pull_request
        || integration.evidence["merge_sha"] != frozen.merge.merge_sha
    {
        return Err(refused(
            "the verified integration differs from the recorded merge",
        ));
    }
    if !integration.review.is_empty() {
        return Err(refused(
            "later edits of the retained change require owner review through workspace delivery",
        ));
    }
    Ok(
        json!({"pull_request_url":frozen.merge.url, "merge_sha":frozen.merge.merge_sha,
        "main_head":frozen.main.head, "main_ci":"passed"})
        .to_string(),
    )
}

impl Basis {
    pub(crate) async fn recheck(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        id: &Identity,
        result: &RecordedResult,
    ) -> Result<()> {
        if basis(tx, id, result, self.merge.operation_id).await? != *self {
            return Err(refused(
                "the delivery target or synced main changed during verification",
            ));
        }
        Ok(())
    }
}

/// Only after Graph reports absence. The caller rechecks this proof under
/// the same locks as authorization of the identical resend.
pub(crate) async fn verify_workspace_resend(
    state: &AppState,
    result: &RecordedResult,
    operation: Uuid,
) -> Result<(Identity, Basis)> {
    let mut tx = state.store.pool.begin().await.map_err(db)?;
    let id = aq_delivery::retained_publication::identity(
        &mut *tx,
        result.spec.lifecycle.project_id,
        result.report.report_id,
        result.receipt.report_digest.as_str(),
        result.spec.source.repository_id,
    )
    .await
    .map_err(error)?;
    let frozen = basis(&mut tx, &id, result, operation).await?;
    let accepted = workspaces::accepted_main_head(
        state,
        &mut tx,
        result,
        &frozen.merge,
        &frozen.main.reference,
    )
    .await?
    .ok_or_else(|| refused("the workspace merge acceptance is missing"))?;
    tx.rollback().await.map_err(db)?;
    if accepted != frozen.main.head {
        verify(state, &id, &frozen).await?;
    }
    Ok((id, frozen))
}

/// Leave the historical replay in place. Native completion supersedes the
/// hold together with the Graph receipt and the release of the original claim.
pub(super) async fn settle(
    state: &AppState,
    id: &Identity,
    operation: Uuid,
    actor: &ActorPin,
) -> Result<Option<Settled>> {
    let mut tx = state.store.pool.begin().await.map_err(db)?;
    if !candidate(state, &mut tx, id).await? {
        return Ok(None);
    }
    let result = eligible_result(state, &mut tx, id).await?;
    aq_profiled_state::result_reads::lock_settlement(&mut tx, id.report_id)
        .await
        .map_err(db)?;
    if !candidate(state, &mut tx, id).await? {
        return Ok(Some(Settled::Stale));
    }
    eligible_attempt(&mut tx, id).await?;
    let frozen = basis(&mut tx, id, &result, operation).await?;
    let accepted = workspaces::accepted_main_head(
        state,
        &mut tx,
        &result,
        &frozen.merge,
        &frozen.main.reference,
    )
    .await?;
    // A possible write needs its receipt before another forge read.
    let pending = aq_profiled_state::graph_completion::lock_row(&mut tx, id.report_id)
        .await
        .map_err(db)?
        .as_ref()
        .map(aq_profiled_state::graph_completion::status)
        .transpose()
        .map_err(db)?
        .is_some_and(|s| {
            s.disposition == aq_profiled_state::graph_completion::AutoDisposition::Possible
        });
    tx.rollback().await.map_err(db)?;

    if !pending && accepted.as_deref() != Some(&frozen.main.head) {
        let evidence = verify(state, id, &frozen).await?;
        let mut tx = state.store.pool.begin().await.map_err(db)?;
        let result = eligible_result(state, &mut tx, id).await?;
        aq_profiled_state::result_reads::lock_settlement(&mut tx, id.report_id)
            .await
            .map_err(db)?;
        if !candidate(state, &mut tx, id).await? {
            return Ok(Some(Settled::Stale));
        }
        eligible_attempt(&mut tx, id).await?;
        settlement::reviewed_overlap_owner_gates(&mut tx, &result).await?;
        frozen.recheck(&mut tx, id, &result).await?;
        actor
            .fence_delegation(&mut tx, (state.clock)().timestamp_millis())
            .await?;
        if workspaces::accepted_main_head(
            state,
            &mut tx,
            &result,
            &frozen.merge,
            &frozen.main.reference,
        )
        .await?
        .is_none()
        {
            workspaces::accept_home_merge(
                state,
                &mut tx,
                &result,
                &frozen.merge,
                &frozen.main.reference,
                actor.id(),
                &evidence,
            )
            .await?;
        }
        tx.commit().await.map_err(db)?;
    }

    settlement::complete_workspace_target(state, id, &frozen, actor)
        .await
        .map(Some)
}
