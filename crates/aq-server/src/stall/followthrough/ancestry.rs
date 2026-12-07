//! Prepare exact report and CI evidence for the authoritative ancestry route.
mod protected_ci;

use super::{Result, app_error, observe::Pending};
use crate::{
    AppState,
    profiled_execution::{results, settlement::publication::ancestry},
};
use aq_delivery::{
    PublicationMode,
    commands::GitTarget,
    local_integration::{self as ci, CiCommand},
    main_sync::{self, MainSync},
};
use serde_json::{Value, json};

pub(super) async fn granted_evidence(
    state: &AppState,
    row: &Pending,
) -> Result<std::result::Result<Value, String>> {
    let subject = ancestry::Subject {
        project: row.project,
        report: row.report,
        revision: &row.revision,
    };
    let (mut observation, main) =
        match ancestry::recovery_candidate(state, &subject, row.attempt).await {
            Ok(candidate) => candidate,
            Err(error) => return Ok(Err(error.to_api_error().message)),
        };
    if let Some(main) = main {
        observation.commands = match attested_ci(state, &main).await? {
            Some(commands) if ci::passed(&commands) => commands,
            Some(_) => return Ok(Err(format!("{} at {}", ancestry::CI_FAILED, main.head))),
            None => match protected_ci::collect(state, &main).await? {
                Ok(commands) => commands,
                Err(reason) => return Ok(Err(format!("{reason} at {}", main.head))),
            },
        };
    }
    let mut params = serde_json::to_value(observation)?;
    // The registry sets the operation_id from the effect's durable identity.
    params
        .as_object_mut()
        .expect("observation object")
        .remove("operation_id");
    params["project_id"] = json!(row.project);
    params["report_id"] = json!(row.report);
    params["revision"] = json!(row.revision);
    Ok(Ok(params))
}

pub(super) async fn evidence(state: &AppState, row: &Pending) -> Result<Option<Value>> {
    let Some(retention) = &state.source_retention else {
        return Ok(None);
    };
    let pool = &state.store.pool;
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
    let Some(commands) = attested_ci(state, &main).await?.filter(|c| ci::passed(c)) else {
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

async fn attested_ci(state: &AppState, main: &MainSync) -> Result<Option<Vec<CiCommand>>> {
    let recorded: Option<Value> = sqlx::query_scalar(
        "SELECT c.evidence->'commands' FROM profiled_check_evidence c
         JOIN profiled_launches l USING (attempt_id)
         WHERE c.check_id=$1 AND c.validator_digest=$2 AND c.checkpoint=$3
           AND l.execution_spec#>>'{lifecycle,project_id}'=$4::uuid::text
           AND l.execution_spec#>>'{source,repository_id}'=$5::uuid::text
           AND l.execution_spec#>>'{source,repository_binding_generation}'=$6::bigint::text
           AND c.evidence->>'kind'='owner_or_project_supervisor_ci_attestation'
           AND c.evidence->>'head'=c.checkpoint
         ORDER BY c.recorded_at_ms DESC, c.attempt_id, c.source_operation_id LIMIT 1",
    )
    .bind(ci::CHECK)
    .bind(ci::required_check().validator.digest.as_str())
    .bind(&main.head)
    .bind(main.project_id)
    .bind(main.repository_id)
    .bind(i64::try_from(main.binding_generation)?)
    .fetch_optional(&state.store.pool)
    .await?;
    Ok(recorded
        .and_then(|v| serde_json::from_value(v).ok())
        .filter(|c: &Vec<CiCommand>| ci::valid_commands(c)))
}
