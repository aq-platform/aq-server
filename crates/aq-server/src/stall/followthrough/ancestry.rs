//! Read exact-head CI already attested through the owner's integration check.
//! The recovery route owns the final ancestry, revert and scope checks.
use super::{Result, app_error, observe::Pending};
use crate::{
    AppState,
    profiled_execution::{has_delivery_grant, results},
};
use aq_delivery::{
    PublicationMode,
    commands::GitTarget,
    local_integration::{self as ci, CiCommand},
    main_sync,
};
use serde_json::{Value, json};

pub(super) async fn evidence(state: &AppState, row: &Pending) -> Result<Option<Value>> {
    let Some(retention) = &state.source_retention else {
        return Ok(None);
    };
    let pool = &state.store.pool;
    if has_delivery_grant(pool, row.attempt)
        .await
        .map_err(app_error)?
    {
        return Ok(None);
    }
    let binding = crate::project_bindings::current(state, row.project)
        .await
        .map_err(app_error)?
        .binding;
    let Some(target) = binding
        .publication
        .filter(|target| target.mode == PublicationMode::FastForward)
    else {
        return Ok(None);
    };
    if binding.repository_id != row.repository {
        return Ok(None);
    }
    let git = GitTarget {
        repository_id: binding.repository_id,
        binding_generation: binding.repository_binding_generation,
    };
    let Some(main) = main_sync::latest(
        pool,
        &main_sync::Scope::new(
            row.project,
            git.repository_id,
            git.binding_generation,
            &target.target,
        ),
    )
    .await?
    else {
        return Ok(None);
    };
    let recorded: Vec<Value> = sqlx::query_scalar(
        "SELECT c.evidence->'commands' FROM profiled_check_evidence c
         JOIN profiled_launches l USING (attempt_id)
         WHERE c.check_id=$1 AND c.validator_digest=$2 AND c.checkpoint=$3
           AND l.execution_spec#>>'{lifecycle,project_id}'=$4::uuid::text
           AND l.execution_spec#>>'{source,repository_id}'=$5::uuid::text
           AND l.execution_spec#>>'{source,repository_binding_generation}'=$6::bigint::text
           AND c.evidence->>'kind'='owner_or_project_supervisor_ci_attestation'
         ORDER BY c.recorded_at_ms DESC, c.attempt_id, c.source_operation_id LIMIT 1",
    )
    .bind(ci::CHECK)
    .bind(ci::required_check().validator.digest.as_str())
    .bind(&main.head)
    .bind(row.project)
    .bind(row.repository)
    .bind(i64::try_from(git.binding_generation)?)
    .fetch_all(pool)
    .await?;
    let Some(commands) = recorded
        .into_iter()
        .next()
        .and_then(|v| serde_json::from_value::<Vec<CiCommand>>(v).ok())
        .filter(|c| ci::passed(c))
    else {
        return Ok(None);
    };

    let mut tx = pool.begin().await?;
    let result = results::load_locked(state, &mut tx, row.report)
        .await
        .map_err(app_error)?;
    if !result.is_current_report_head
        || result.spec.source.repository_binding_generation != git.binding_generation
    {
        return Ok(None);
    }
    let source = crate::source_retention::first_confirmed_locked(&mut tx, &result)
        .await
        .map_err(app_error)?;
    tx.rollback().await?;
    let Some((_, source)) = source else {
        return Ok(None);
    };
    let original = source.manifest.checkpoint.hex;
    let contains =
        main_sync::commit_contains(&retention.config.git_socket, &git, &original, &main.head).await;
    if !matches!(contains, Ok(true)) {
        return Ok(None);
    }
    Ok(Some(json!({
        "project_id":row.project,"report_id":row.report,"revision":row.revision,
        "attempt_id":row.attempt,"assignment_generation":result.report.binding.assignment_generation,
        "original_head":original,"published_head":main.head,"commands":commands,
    })))
}
