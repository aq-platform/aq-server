//! Prepare exact report and CI evidence for the authoritative ancestry route.
mod protected_ci;

use super::{Result, observe::Pending};
use crate::{AppState, profiled_execution::settlement::publication::ancestry};
use aq_delivery::{
    local_integration::{self as ci, CiCommand},
    main_sync::MainSync,
};
use serde_json::{Value, json};

pub(super) async fn evidence(
    state: &AppState,
    row: &Pending,
) -> Result<std::result::Result<Value, String>> {
    let subject = ancestry::Subject {
        project: row.project,
        report: row.report,
        revision: &row.revision,
    };
    let candidate = if row.git_granted {
        ancestry::recovery_candidate(state, &subject, row.attempt).await
    } else {
        ancestry::retained_recovery_candidate(state, &subject, row.attempt).await
    };
    let (mut observation, main) = match candidate {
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

async fn attested_ci(state: &AppState, main: &MainSync) -> Result<Option<Vec<CiCommand>>> {
    let same_binding = aq_delivery::binding_refs::refs_only_sql(
        "$5::uuid",
        "(l.execution_spec#>>'{source,repository_binding_generation}')::bigint",
        "$6::bigint",
    );
    let recorded: Option<Value> = sqlx::query_scalar(&format!(
        "SELECT c.evidence->'commands' FROM profiled_check_evidence c
         JOIN profiled_launches l USING (attempt_id)
         WHERE c.check_id=$1 AND c.validator_digest=$2 AND c.checkpoint=$3
           AND l.execution_spec#>>'{{lifecycle,project_id}}'=$4::uuid::text
           AND l.execution_spec#>>'{{source,repository_id}}'=$5::uuid::text
           AND {same_binding}
           AND c.evidence->>'kind'='owner_or_project_supervisor_ci_attestation'
           AND c.evidence->>'head'=c.checkpoint
         ORDER BY c.recorded_at_ms DESC, c.attempt_id, c.source_operation_id LIMIT 1",
    ))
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
