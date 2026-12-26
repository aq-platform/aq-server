//! A supervisor's explicit CI receipt on a retained integration head.
//! Records check evidence without approving any independent human phase.
use super::*;
use aq_delivery::local_integration::{self as input, CiCommand};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct Check {
    operation_id: Uuid,
    head: String,
    commands: Vec<CiCommand>,
}
pub(super) fn routes() -> Router<AppState> {
    Router::new().route(
        "/api/projects/{project_id}/results/{report_id}/revisions/{revision}/integration/check",
        axum::routing::post(record),
    )
}
fn conflict() -> AppError {
    AppError::Conflict(
        "integration check must bind the exact current retained integration result".into(),
    )
}
async fn record(
    State(state): State<AppState>,
    RequireOwner(user): RequireOwner,
    Path((project, report, revision)): Path<(Uuid, Uuid, String)>,
    Json(check): Json<Check>,
) -> Result<Json<Value>> {
    if check.operation_id.is_nil() || !input::valid_commands(&check.commands) {
        return Err(AppError::BadRequest(
            "executed CI commands and a non-nil operation ID required".into(),
        ));
    }
    let actor = ActorPin::observe(&state, &user).await?;
    let mut tx = state.store.pool.begin().await.map_err(db)?;
    let result = super::super::results::load_locked(&state, &mut tx, report).await?;
    if result.spec.source.project_id != project
        || result.receipt.report_digest.as_str() != revision
        || !result.is_current_report_head
    {
        return Err(conflict());
    }
    let plan = super::super::local_integration::active(&mut tx, result.spec.task.task_id)
        .await?
        .ok_or_else(conflict)?;
    let mut bound: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM retained_local_integration_attempts WHERE operation_id=$1 AND attempt_id=$2)",
    )
    .bind(plan.operation)
    .bind(result.report.binding.attempt_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(db)?;
    if !bound && super::super::local_integration::retries_available(&mut tx).await? {
        bound = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM retained_local_integration_retry_attempts WHERE integration_operation=$1 AND attempt_id=$2)")
            .bind(plan.operation).bind(result.report.binding.attempt_id).fetch_one(&mut *tx).await.map_err(db)?;
    }
    if !bound {
        return Err(conflict());
    }
    let (source_op, source) = crate::source_retention::first_confirmed_locked(&mut tx, &result)
        .await?
        .ok_or_else(conflict)?;
    if source.manifest.checkpoint.hex != check.head {
        return Err(conflict());
    }
    let required = input::required_check();
    if !result.outcome.required_checks.contains(&required) {
        return Err(conflict());
    }
    actor.fence(&mut tx).await?;
    let verdict = if input::passed(&check.commands) {
        "passed"
    } else {
        "failed"
    };
    let evidence = json!({"operation_id":check.operation_id,"actor_id":actor.id(),
        "kind":"owner_or_project_supervisor_ci_attestation","report_id":report,"revision":revision,
        "head":check.head,"commands":check.commands,"integration":plan.evidence()});
    sqlx::query("INSERT INTO profiled_check_evidence(attempt_id,check_id,source_operation_id,checkpoint,validator_digest,verdict,evidence,recorded_at_ms)
        VALUES($1,$2,$3,$4,$5,$6,$7,$8) ON CONFLICT DO NOTHING")
        .bind(result.report.binding.attempt_id).bind(input::CHECK).bind(source_op).bind(&check.head)
        .bind(required.validator.digest.as_str()).bind(verdict).bind(&evidence).bind((state.clock)().timestamp_millis())
        .execute(&mut *tx).await.map_err(db)?;
    let saved: Value = sqlx::query_scalar("SELECT evidence FROM profiled_check_evidence WHERE attempt_id=$1 AND check_id=$2 AND source_operation_id=$3")
        .bind(result.report.binding.attempt_id).bind(input::CHECK).bind(source_op)
        .fetch_one(&mut *tx).await.map_err(db)?;
    if saved != evidence {
        return Err(conflict());
    }
    tx.commit().await.map_err(db)?;
    // Normal checks/publication/Graph CAS apply; HumanOwner policies stay
    // pending with their separate decision owner.
    let status = if let Some(delivery) = state.delivery() {
        super::super::settlement::publication::deliver_then_settle(&state, &delivery, report)
            .await?
    } else {
        super::super::settlement::settle_after_record(&state, report).await?
    };
    Ok(Json(
        json!({"check":saved,"verdict":verdict,"settlement":status}),
    ))
}
