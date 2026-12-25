//! Guarded source-loss disposition. Unknown custody always refuses; recoverable
//! source stays with its recovery owner. Worker observations carry no release authority.
use super::*;
use crate::worker_api::{AuthenticatedNode, authenticate_context, lock_current_node};
use aq_admission::{ArtifactRef, LaunchBinding};
use axum::http::HeaderMap;
use sqlx::{Postgres, Transaction};

const MAX_AGE_MS: i64 = 60_000;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct CustodyReport {
    pub operation_id: Uuid,
    pub binding: LaunchBinding,
    pub boot_id: Uuid,
    pub stop_receipt_digest: String,
    pub observed_at_ms: i64,
    pub worktree_present: bool,
    pub sandbox_present: bool,
    pub checkpoints_present: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GuardedRequest {
    pub operation_id: Uuid,
    pub reason: String,
    pub custody_operation_id: Uuid,
}

#[derive(Clone, Copy)]
pub(super) enum Refusal {
    OperationConflict,
    AlreadyDisposed,
    NotStopped,
    ResultReported,
    LocalCustodyPresent,
    LocalAbsenceUnproven,
    LocalAbsenceStale,
    TransferInFlight,
    SourceRetained,
    CentralCustodyPresent,
    CentralCustodyUnverified,
    GitPushUnresolved,
    Protected,
    EffectsUnresolved,
}

impl From<Refusal> for AppError {
    fn from(reason: Refusal) -> Self {
        let (code, detail) = match reason {
            Refusal::OperationConflict => (
                "source_loss_operation_conflict",
                "retry with the original operation and evidence",
            ),
            Refusal::AlreadyDisposed => (
                "source_loss_already_disposed",
                "this attempt already has a disposition",
            ),
            Refusal::NotStopped => (
                "source_loss_not_stopped",
                "a held attempt with a verified stop is required",
            ),
            Refusal::ResultReported => (
                "source_loss_result_reported",
                "the attempt has a result report that must be settled",
            ),
            Refusal::LocalCustodyPresent => (
                "source_loss_local_custody_present",
                "the worker still holds source; recover it from the worker",
            ),
            Refusal::LocalAbsenceUnproven => (
                "source_loss_local_absence_unproven",
                "use the latest custody report from the assigned enrolled worker for this stop",
            ),
            Refusal::LocalAbsenceStale => (
                "source_loss_local_absence_stale",
                "have the enrolled worker on its current boot check custody again",
            ),
            Refusal::TransferInFlight => (
                "source_loss_transfer_in_flight",
                "a source upload or import is in flight",
            ),
            Refusal::SourceRetained => {
                ("source_loss_source_retained", "recover the retained source")
            }
            Refusal::CentralCustodyPresent => (
                "source_loss_central_custody_present",
                "central custody holds recoverable material",
            ),
            Refusal::CentralCustodyUnverified => (
                "source_loss_central_custody_unverified",
                "central aq-git absence could not be confirmed",
            ),
            Refusal::GitPushUnresolved => (
                "source_loss_git_push_unresolved",
                "a recorded Git push has no verified custody outcome",
            ),
            Refusal::Protected => (
                "source_loss_protected",
                "settlement, publication or an owner decision protects this attempt",
            ),
            Refusal::EffectsUnresolved => (
                "source_loss_effects_unresolved",
                "an effect is in flight or its outcome is unresolved",
            ),
        };
        AppError::SourceLossRefused(code, detail.into())
    }
}

fn custody_refused(code: &'static str, detail: &str) -> AppError {
    AppError::SourceLossRefused(code, detail.into())
}

/// The enrolled custodian reports all worktrees, sandbox/copy-back material and
/// local checkpoints for the exact launch. A freed slot is never absence proof.
pub async fn record_custody(
    state: &AppState,
    node: &AuthenticatedNode,
    report: &CustodyReport,
) -> Result<Value, AppError> {
    if node.delegated().is_some() {
        return Err(AppError::Forbidden(
            "source custody requires node credential".into(),
        ));
    }
    let now = (state.clock)().timestamp_millis();
    if report.operation_id.is_nil() || report.observed_at_ms <= 0 || report.observed_at_ms > now {
        return Err(AppError::BadRequest(
            "invalid custody identity or time".into(),
        ));
    }
    let mut tx = state.store.pool.begin().await.map_err(db)?;
    for statement in [
        "SET LOCAL lock_timeout='2s'",
        "SET LOCAL statement_timeout='5s'",
    ] {
        sqlx::query(statement).execute(&mut *tx).await.map_err(db)?;
    }
    lock_current_node(&mut tx, node).await?;
    let row = sqlx::query(
        "SELECT a.node_id,l.launch_binding,h.state,
         encode(sha256(s.receipt_bytes),'hex') AS stop,
         (convert_from(s.receipt_bytes,'UTF8')::jsonb->>'recorded_at_ms')::bigint AS stopped_at
         FROM execution_attempts a JOIN profiled_launches l USING(attempt_id)
         JOIN profiled_authority_hot h USING(attempt_id)
         JOIN profiled_stopped_receipts s USING(attempt_id)
         WHERE a.attempt_id=$1 FOR UPDATE OF a,h",
    )
    .bind(report.binding.attempt_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?
    .filter(|r| r.get::<Uuid, _>("node_id") == node.id())
    .ok_or_else(|| {
        custody_refused(
            "source_custody_unknown_attempt",
            "no stopped attempt for this worker",
        )
    })?;
    let binding: LaunchBinding =
        serde_json::from_value(row.get("launch_binding")).map_err(|_| AppError::Internal)?;
    let hot: Value = row.get("state");
    if binding != report.binding {
        return Err(custody_refused(
            "source_custody_assignment_mismatch",
            "send the original launch binding",
        ));
    }
    if enrolled_boot(&mut tx, node.id()).await? != Some(report.boot_id) {
        return Err(custody_refused(
            "source_custody_stale_boot",
            "report from the worker's current boot",
        ));
    }
    if hot["stop"]["kind"] != "stopped"
        || hot["status"] != "finished"
        || hot["stop"]["receipt"]["digest"] != row.get::<String, _>("stop")
    {
        return Err(custody_refused(
            "source_custody_stop_not_recorded",
            "record a verified stop first",
        ));
    }
    if row.get::<String, _>("stop") != report.stop_receipt_digest {
        return Err(custody_refused(
            "source_custody_stop_receipt_mismatch",
            "send the original stop receipt digest",
        ));
    }
    if report.observed_at_ms < row.get::<i64, _>("stopped_at") {
        return Err(custody_refused(
            "source_custody_stale_observation",
            "inspect custody again after the stop",
        ));
    }
    let value = json!(report);
    let old: Option<Value> =
        sqlx::query_scalar("SELECT report FROM stopped_source_custody WHERE operation_id=$1")
            .bind(report.operation_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db)?;
    if let Some(old) = old {
        return if old == value {
            Ok(old)
        } else {
            Err(custody_refused(
                "source_custody_operation_conflict",
                "retry with the original custody report",
            ))
        };
    }
    let previous: Option<i64> = sqlx::query_scalar(
        "SELECT (report->>'observed_at_ms')::bigint FROM stopped_source_custody WHERE attempt_id=$1 ORDER BY sequence DESC LIMIT 1"
    ).bind(binding.attempt_id).fetch_optional(&mut *tx).await.map_err(db)?;
    if now - report.observed_at_ms > MAX_AGE_MS
        || previous.is_some_and(|at| report.observed_at_ms <= at)
    {
        return Err(custody_refused(
            "source_custody_stale_observation",
            "inspect custody again after the last report",
        ));
    }
    sqlx::query("INSERT INTO stopped_source_custody(operation_id,attempt_id,node_id,boot_id,report,recorded_at_ms) VALUES($1,$2,$3,$4,$5,$6)")
        .bind(report.operation_id).bind(binding.attempt_id).bind(node.id()).bind(report.boot_id)
        .bind(&value).bind(now).execute(&mut *tx).await.map_err(db)?;
    tx.commit().await.map_err(db)?;
    Ok(value)
}

pub(super) async fn verify_locked(
    state: &AppState,
    tx: &mut Transaction<'_, Postgres>,
    attempt: Uuid,
    custody: Uuid,
    hot: &Value,
) -> Result<Value, AppError> {
    // Reconcile from the full ledger, even if custody will send the attempt to recovery.
    let stop: ArtifactRef =
        serde_json::from_value(hot["stop"]["receipt"].clone()).map_err(|_| AppError::Internal)?;
    let (effects, receipt, _) =
        super::super::stopped_settlement::effects_locked(tx, attempt, &stop).await?;
    let effects = receipt
        .filter(|_| effects == "reconciled")
        .map(|receipt| json!(crate::execution::profiled::Effects::Quiescent { receipt }));
    if let Some(evidence) = effects
        .as_ref()
        .filter(|evidence| **evidence != hot["effects"])
    {
        sqlx::query("UPDATE profiled_authority_hot SET state=jsonb_set(state,'{effects}',$2) WHERE attempt_id=$1")
            .bind(attempt)
            .bind(evidence)
            .execute(&mut **tx)
            .await
            .map_err(db)?;
    }

    let row: Option<(Uuid, Value, Value)> = sqlx::query_as(
        "SELECT a.node_id,c.report,l.launch_binding
         FROM stopped_source_custody c JOIN execution_attempts a USING(attempt_id)
         JOIN profiled_launches l USING(attempt_id)
         WHERE c.attempt_id=$1 AND c.node_id=a.node_id ORDER BY c.sequence DESC LIMIT 1",
    )
    .bind(attempt)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)?;
    let local = if let Some((node, report, binding)) = row {
        let report: CustodyReport =
            serde_json::from_value(report).map_err(|_| AppError::Internal)?;
        (binding == json!(report.binding) && report.stop_receipt_digest == stop.digest.as_str())
            .then_some((node, report))
    } else {
        None
    };
    if local.as_ref().is_some_and(|(_, report)| {
        report.worktree_present || report.sandbox_present || report.checkpoints_present
    }) {
        return Err(Refusal::LocalCustodyPresent.into());
    }

    let (in_flight, retained): (bool, bool) = sqlx::query_as(
        "SELECT EXISTS(SELECT FROM source_transfers WHERE attempt_id=$1
             AND (state IN ('uploading','import_pending') OR (state='rejected' AND dispatch_intent)))
         OR EXISTS(SELECT FROM lfs_checkpoint_imports WHERE attempt_id=$1
             AND state IN ('staging','staged') AND NOT staging_released),
         EXISTS(SELECT FROM source_transfers WHERE attempt_id=$1
             AND (state='retained' OR (state='rejected' AND NOT staging_released)))
         OR EXISTS(SELECT FROM lfs_checkpoint_imports WHERE attempt_id=$1 AND state='accepted'
             AND (NOT staging_released OR handle_released_at_ms IS NULL))
         OR EXISTS(SELECT FROM delivery_pushed_results WHERE attempt_id=$1)
         OR EXISTS(SELECT FROM profiled_launch_source_exports WHERE attempt_id=$1)
         OR EXISTS(SELECT FROM source_bases WHERE attempt_id=$1)",
    ).bind(attempt).fetch_one(&mut **tx).await.map_err(db)?;
    if in_flight {
        return Err(Refusal::TransferInFlight.into());
    }
    if hot["retention"]["kind"] == "retained" {
        return Err(Refusal::SourceRetained.into());
    }
    if retained {
        return Err(Refusal::CentralCustodyPresent.into());
    }
    let protected: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM task_holds_current t JOIN execution_attempts a USING(task_id)
                       WHERE a.attempt_id=$1 AND t.ends_on->>'on'<>'new_attempt')
             OR EXISTS(SELECT FROM playbook_host_operations op JOIN execution_attempts a ON op.subject_id=a.task_id::text
                       WHERE a.attempt_id=$1 AND op.status='running' AND op.request ? 'result_ready')",
    ).bind(attempt).fetch_one(&mut **tx).await.map_err(db)?;
    let expiry: Value = sqlx::query_scalar(&format!(
        "SELECT {EXPIRY_FACTS} FROM execution_attempts a JOIN profiled_authority_hot h USING(attempt_id) WHERE a.attempt_id=$1"
    )).bind(attempt).fetch_one(&mut **tx).await.map_err(db)?;
    if protected
        || expiry["owner_decision"] != false
        || expiry["publication_indeterminate"] != false
    {
        return Err(Refusal::Protected.into());
    }

    let central = central_locked(state, tx, attempt).await?;
    if matches!(central, Central::Present) {
        return Err(Refusal::CentralCustodyPresent.into());
    }
    let (node, report) = local
        .filter(|(_, report)| report.operation_id == custody)
        .ok_or(Refusal::LocalAbsenceUnproven)?;
    let now = (state.clock)().timestamp_millis();
    if enrolled_boot(tx, node).await? != Some(report.boot_id)
        || now < report.observed_at_ms
        || now - report.observed_at_ms > MAX_AGE_MS
    {
        return Err(Refusal::LocalAbsenceStale.into());
    }

    let task_ref = match central {
        Central::Absent(task_ref) => task_ref,
        Central::Present => return Err(Refusal::CentralCustodyPresent.into()),
        Central::PushUnresolved => return Err(Refusal::GitPushUnresolved.into()),
        Central::Unverified => return Err(Refusal::CentralCustodyUnverified.into()),
    };
    let effects = effects.ok_or(Refusal::EffectsUnresolved)?;
    Ok(
        json!({"custody_operation_id":custody,"local":report,"central_task_ref":task_ref,"central_head":null,"effects":"reconciled","effects_receipt":effects}),
    )
}

async fn enrolled_boot(
    tx: &mut Transaction<'_, Postgres>,
    node: Uuid,
) -> Result<Option<Uuid>, AppError> {
    let boot: Option<String> = sqlx::query_scalar(
        "SELECT COALESCE(d.boot_id::text,e.state#>>'{identity,boot_id}')
         FROM nodes n JOIN execution_nodes e ON e.node_id=n.id
         LEFT JOIN delegated_node_boots d ON d.node_id=n.id WHERE n.id=$1 AND n.revoked_at IS NULL",
    )
    .bind(node)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)?
    .flatten();
    Ok(boot.and_then(|boot| boot.parse().ok()))
}

enum Central {
    Absent(String),
    Present,
    PushUnresolved,
    Unverified,
}

async fn central_locked(
    state: &AppState,
    tx: &mut Transaction<'_, Postgres>,
    attempt: Uuid,
) -> Result<Central, AppError> {
    // Smart HTTP records push intent under the attempt lock before forwarding.
    // Read the refs and those intents under the same fence.
    let grant = sqlx::query(
        "SELECT g.repository_id,g.task_ref,cardinality(g.pushed_heads)>0 AS pushed,
                (l.execution_spec#>>'{source,repository_binding_generation}')::bigint AS generation,
                t.repository_id AS try_repository,t.binding_generation AS try_generation
         FROM delivery_git_grants g JOIN profiled_launches l USING(attempt_id)
         LEFT JOIN environment_try_refs t USING(attempt_id) WHERE g.attempt_id=$1",
    )
    .bind(attempt)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)?;
    let (Some(grant), Some(retention)) = (grant, &state.source_retention) else {
        return Ok(Central::Unverified);
    };
    let Some(launched) = grant
        .get::<Option<i64>, _>("generation")
        .and_then(|n| u64::try_from(n).ok())
    else {
        return Ok(Central::Unverified);
    };
    let repository_id = grant.get("repository_id");
    let target = aq_delivery::commands::GitTarget {
        repository_id,
        binding_generation: aq_delivery::binding_refs::current(&mut **tx, repository_id, launched)
            .await
            .map_err(db)?,
    };
    let git = aq_delivery::commands::SocketGit::new(&retention.config.git_socket);
    let task_ref: String = grant.get("task_ref");
    // A ref still at its lease also holds recoverable source.
    let task = git.show_ref(&target, &task_ref).await;
    if matches!(task, Ok(Some(_))) {
        return Ok(Central::Present);
    }
    if let Some(repository_id) = grant.get::<Option<Uuid>, _>("try_repository") {
        let target = aq_delivery::commands::GitTarget {
            repository_id,
            binding_generation: aq_delivery::binding_refs::current(
                &mut **tx,
                repository_id,
                grant.get::<i64, _>("try_generation") as u64,
            )
            .await
            .map_err(db)?,
        };
        let try_ref = format!("{}{attempt}", aq_delivery::git_grant::TRY_PREFIX);
        return Ok(match git.show_ref(&target, &try_ref).await {
            Ok(Some(_)) => Central::Present,
            Ok(None) => Central::PushUnresolved,
            Err(_) => Central::Unverified,
        });
    }
    Ok(match task {
        Ok(None) if grant.get::<bool, _>("pushed") => Central::PushUnresolved,
        Ok(None) => Central::Absent(task_ref),
        Err(_) => Central::Unverified,
        Ok(Some(_)) => Central::Present,
    })
}

pub(super) async fn write(
    State(state): State<AppState>,
    RequireOwner(actor): RequireOwner,
    Path(attempt): Path<Uuid>,
    ApiJson(r): ApiJson<GuardedRequest>,
) -> Result<Json<Receipt>, AppError> {
    if r.custody_operation_id.is_nil() {
        return Err(AppError::BadRequest("invalid custody operation ID".into()));
    }
    Ok(Json(
        abandon_inner(
            &state,
            &actor,
            attempt,
            &Request {
                operation_id: r.operation_id,
                reason: r.reason,
            },
            None,
            Some(r.custody_operation_id),
        )
        .await?,
    ))
}

pub fn routes(state: AppState) -> Router<AppState> {
    Router::new()
        .route(
            "/v1/worker/profiled/source-custody",
            axum::routing::post(report),
        )
        .layer(DefaultBodyLimit::max(8192))
        .with_state(state.control_view())
}
async fn report(
    State(state): State<AppState>,
    headers: HeaderMap,
    ApiJson(r): ApiJson<CustodyReport>,
) -> Result<Json<Value>, AppError> {
    let node = authenticate_context(&state, &headers).await?;
    Ok(Json(record_custody(&state, &node, &r).await?))
}
