//! Immutable native result claims. Recording never evaluates eligibility,
//! clears a held task, releases source/effects, or changes the graph.
use super::artifacts;
mod origin;
mod retained_source;
use crate::{
    AppState,
    error::AppError,
    execution::authority::{self, Kind, Policy},
    worker_api::AuthenticatedNode,
};
use aq_admission::{
    ArtifactKind, SessionIdentity,
    result_record::{self, Disposition, Receipt},
    transport::ResultReport,
};
use aq_profiled_state::result_reads::Stored;
pub(super) use retained_source::repair;
use sqlx::Row;
use uuid::Uuid;
fn conflict() -> AppError {
    AppError::Conflict("result report conflicts with original stopped owner or report head".into())
}
fn db(error: sqlx::Error) -> AppError {
    if error
        .as_database_error()
        .is_some_and(|e| matches!(e.code().as_deref(), Some("23505" | "23514")))
    {
        conflict()
    } else {
        AppError::Internal
    }
}
fn canonical(value: &impl serde::Serialize) -> Result<Vec<u8>, AppError> {
    aq_profiled_state::result_reads::canonical(value).map_err(|_| AppError::Internal)
}
/// Historical compute occupancy only. This cannot release a task/source claim
/// or create current launch authority. Caller holds node -> attempt/hot locks.
pub(crate) async fn compute_stop_locked(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    node: Uuid,
    binding: &aq_admission::LaunchBinding,
    grant: Uuid,
    expected_stop: &aq_admission::ArtifactRef,
) -> Result<serde_json::Value, AppError> {
    if super::phase_profile::for_attempt_locked(tx, binding.attempt_id)
        .await?
        .is_none()
    {
        return Err(conflict());
    }
    let verified = origin::load_locked(tx, node, binding, grant, false).await?;
    if verified.artifact()? != *expected_stop {
        return Err(conflict());
    }
    let pin = verified.pin();
    Ok(serde_json::json!({
        "kind": pin.kind,
        "execution": pin.execution.ok_or_else(conflict)?,
        "stopped_ack": pin.stopped_ack_bytes.ok_or_else(conflict)?,
    }))
}
/// Records the result, then runs its attempt's settlement path. A duplicate
/// report can replay deferred settlement. Attempts with Git grants only record
/// facts here and wait for the delivery playbook.
pub async fn record(
    state: &AppState,
    node: &AuthenticatedNode,
    report: &ResultReport,
) -> Result<Receipt, AppError> {
    let (pool, attempt) = (&state.store.pool, report.binding.attempt_id);
    let enrolled = super::has_delivery_grant(pool, attempt).await?;
    let (receipt, checkpoint) = match record_only(state, node, report).await {
        // The attempt was released (its task cancelled): tell the worker, which retried forever.
        Err(AppError::Conflict(_))
            if aq_machine_control::attempt_released(pool, attempt, node.id()).await =>
        {
            return Err(AppError::ExecutionCancelled);
        }
        recorded => recorded?,
    };
    if checkpoint {
        if let Err(error) =
            super::settlement::record_replacement_facts(state, report.report_id).await
        {
            tracing::warn!(report_id = %report.report_id, ?error, "checkpoint facts deferred");
        }
        return Ok(receipt);
    }
    // A launch failure goes to no settlement or delivery: its replacement facts
    // free the task now (the rework sweep repeats this if it is deferred).
    let mut conn = pool.acquire().await.map_err(db)?;
    let launch_failed =
        aq_machine_control::launch_failure::report_failed(&mut conn, report.report_id);
    let launch_failed = launch_failed.await.map_err(db)?;
    drop(conn);
    if let Some(limit) = report.provider_limit {
        // The provider's limit, not the node's or the task's: it goes on the account,
        // and the pair's streak moves only if the agent did take a turn.
        super::provider_limit::reported(state, attempt, limit).await;
        if report.agent_turns.is_some_and(|turns| turns > 0) {
            super::launch_health::succeeded(state, attempt).await;
        }
    } else if launch_failed {
        let reason = serde_json::json!(report.stop.reason);
        let reason = reason.as_str().unwrap_or("stopped");
        let error = format!("{reason}: {}", report.conclusion.as_str());
        super::launch_health::failed(state, attempt, &error).await;
    } else {
        super::launch_health::succeeded(state, attempt).await;
    }
    if launch_failed
        && let Err(error) =
            super::settlement::record_replacement_facts(state, report.report_id).await
    {
        tracing::warn!(report_id = %report.report_id, ?error, "launch failure facts deferred");
    }
    if enrolled {
        if let Err(error) = super::settlement::record_facts(state, report.report_id).await {
            tracing::warn!(report_id = %report.report_id, ?error, "result facts deferred");
        }
        return Ok(receipt);
    }
    if launch_failed {
        return Ok(receipt);
    }
    match super::settlement::settle_after_record(state, report.report_id).await {
        // D1: an accepted result waiting only on required delivery is published
        // detached from this request, so a dropped client cannot cancel a
        // publication between dispatch and receipt.
        Ok(Some(s)) if super::settlement::publication::awaits_delivery(&s) => {
            if let Some(delivery) = state.delivery() {
                let (state, report_id) = (state.clone(), report.report_id);
                tokio::spawn(async move {
                    match super::settlement::publication::deliver_then_settle(
                        &state, &delivery, report_id,
                    )
                    .await
                    {
                        Ok(s) => {
                            tracing::info!(%report_id, settlement = ?s.map(|s| (s.disposition, s.reason)), "delivery settlement")
                        }
                        Err(error) => {
                            tracing::warn!(%report_id, ?error, "delivery settlement deferred")
                        }
                    }
                });
            }
        }
        Ok(_) => {}
        Err(error) => {
            tracing::warn!(report_id = %report.report_id, ?error, "automatic settlement deferred");
        }
    }
    Ok(receipt)
}
/// Spec 0016 §5.2: [`record`] of a report that names the task branch its node
/// pushed (at the named head in central aq-git) or a push conflict.
pub async fn record_pushed(
    state: &AppState,
    node: &AuthenticatedNode,
    report: &ResultReport,
    headers: &axum::http::HeaderMap,
) -> Result<Receipt, AppError> {
    if let Some(receipt) = superseded(state, node, report).await? {
        return Ok(receipt);
    }
    let confirmed = async {
        super::git_grant::workspaces::extensions::checkpoint::require_complete(
            state, node, report, headers,
        )
        .await?;
        super::git_grant::confirm(state, node.id(), report, headers).await
    };
    if let Err(error) = confirmed.await {
        return Err(final_without_source(state, report, error).await);
    }
    pin_candidate(state, report, headers).await?;
    record(state, node, report).await
}
/// A report whose pushed head cannot be confirmed once the stopped-attempt
/// settlement has recorded `source_not_found` for its attempt (aq-git did not
/// show the task branch within `SOURCE_VERIFY_LIMIT_MS`) is answered finally,
/// so its worker frees the slot instead of resending it forever (live
/// 2026-12-25: a 503 every 5 s while recovery waited for that slot). Other
/// refusals, and every refusal before that outcome, are returned unchanged.
async fn final_without_source(
    state: &AppState,
    report: &ResultReport,
    error: AppError,
) -> AppError {
    if !matches!(
        error,
        AppError::Unavailable { .. }
            | AppError::Maintenance(_)
            | AppError::Conflict(_)
            | AppError::WorkspaceSource(_)
    ) {
        return error;
    }
    let attempt = report.binding.attempt_id;
    match super::stopped_settlement::source_not_found(state, attempt).await {
        Ok(true) => {
            tracing::warn!(%attempt, report_id = %report.report_id, refused = ?error,
                "result refused finally: the stopped attempt's source was not found in aq-git");
            AppError::ResultRefusedFinal {
                code: "result_source_not_found",
                detail: "AQ did not find this attempt's task branch in aq-git within the verification bound and recorded source_not_found; the report is not recorded. Archive the attempt and free the slot; the project supervisor decides the lineage".into(),
            }
        }
        Ok(false) => error,
        Err(lookup) => {
            tracing::debug!(%attempt, ?lookup, "stopped source outcome unread");
            error
        }
    }
}
/// The report's own checks. `started_head` is checked here because
/// `aq_admission::result_record` is a pinned compatibility source.
fn validate(report: &ResultReport) -> Result<(), AppError> {
    let commit_id = |head: &str| {
        matches!(head.len(), 40 | 64)
            && head.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    };
    if result_record::validate_report(report).is_err()
        || !report.started_head.as_deref().is_none_or(commit_id)
    {
        return Err(AppError::BadRequest("invalid result report".into()));
    }
    Ok(())
}
/// The answer to a new report of an attempt that no longer holds its task
/// (completed, abandoned or retried through another attempt): it can change
/// nothing, so it is acknowledged without being recorded and the worker
/// archives the attempt and frees its slot. Its pushed head is never checked,
/// its source never retained and nothing is delivered. `None`: the attempt
/// holds its task, or the report is recorded (a replay), and takes the normal
/// path. Only the stop the server acknowledged for the attempt is answered.
async fn superseded(
    state: &AppState,
    node: &AuthenticatedNode,
    report: &ResultReport,
) -> Result<Option<Receipt>, AppError> {
    let (pool, binding) = (&state.store.pool, &report.binding);
    let SessionIdentity::Remote { node_id, .. } = binding.session else {
        return Ok(None);
    };
    if node_id != node.id()
        || !aq_machine_control::attempt_released(pool, binding.attempt_id, node_id).await
    {
        return Ok(None);
    }
    validate(report)?;
    let mut tx = pool.begin().await.map_err(db)?;
    crate::worker_api::lock_current_node(&mut tx, node).await?;
    let view =
        authority::load_locked(state, &mut tx, &binding.session, Policy::IdentityOnly).await?;
    let recorded: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM profiled_result_reports WHERE report_id=$1)",
    )
    .bind(report.report_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(db)?;
    if view.holds_task || recorded {
        return Ok(None);
    }
    if view.kind != Kind::ProfiledV1
        || view.offer_id != binding.offer_id
        || view.launch_manifest_digest.as_ref() != Some(&binding.launch_manifest_digest)
        || view.execution_spec_digest != binding.execution_spec_digest.as_str()
    {
        return Err(conflict());
    }
    let grant = view.grant_id.ok_or_else(conflict)?;
    let terminal = origin::load_locked(&mut tx, node_id, binding, grant, false).await?;
    terminal.require_report(report)?;
    let (_, spec) = load_outcome_locked(&mut tx, binding, view.project_id).await?;
    let receipt = Receipt {
        schema_version: 1,
        operation_id: report.operation_id,
        report_id: report.report_id,
        binding: binding.clone(),
        report_digest: result_record::report_digest(report).map_err(|_| conflict())?,
        expected_outcome: spec.outcome_artifact,
        stopped_receipt: terminal.artifact()?,
        recorded_at_ms: u64::try_from((state.clock)().timestamp_millis())
            .map_err(|_| conflict())?,
        // The only disposition the worker accepts as settled; nothing is stored.
        disposition: Disposition::Recorded,
    };
    receipt.validate_for(report).map_err(|_| conflict())?;
    tracing::info!(report_id = %report.report_id, attempt_id = %binding.attempt_id,
        "result of an attempt that no longer holds its task acknowledged as superseded, not recorded");
    Ok(Some(receipt))
}
/// Git submodules M9b: before a successful result of a parent whose plan
/// sealed a pin transition is recorded, create (or replay) the trusted
/// aq-git candidate from its transport source: the confirmed pushed head,
/// the retained source, or the parent commit itself when nothing changed.
/// The result is then recorded with the candidate as its delivery head.
async fn pin_candidate(
    state: &AppState,
    report: &ResultReport,
    headers: &axum::http::HeaderMap,
) -> Result<(), AppError> {
    use aq_delivery::git_grant::Pushed;
    if !matches!(
        report.outcome,
        aq_admission::transport::ProcessOutcome::Success
    ) {
        return Ok(());
    }
    use super::git_grant::workspaces::submodules::pin_update::candidate::{Source, prepare};
    // `None`: the worker changed nothing; `Some(None)`: a named source is not retained.
    let head: Option<Option<String>> = match Pushed::from_headers(headers) {
        Ok(Some(Pushed::At(at))) => Some(Some(at.head)),
        Ok(Some(Pushed::Conflict)) => return Ok(()),
        Ok(None) if !report.source_receipt_ids.is_empty() => Some(
            sqlx::query_scalar(
                "SELECT receipt#>>'{source,hex}' FROM source_transfers
                 WHERE import_operation_id=ANY($1) AND attempt_id=$2 AND state='retained'
                 ORDER BY array_position($1,import_operation_id) LIMIT 1",
            )
            .bind(&report.source_receipt_ids)
            .bind(report.binding.attempt_id)
            .fetch_optional(&state.store.pool)
            .await
            .map_err(db)?
            .flatten(),
        ),
        Ok(None) => None,
        Err(_) => return Err(AppError::BadRequest("invalid pushed ref headers".into())),
    };
    let source = match &head {
        Some(Some(head)) => Source::Head(head),
        Some(None) => Source::Unretained,
        None => Source::Unchanged,
    };
    prepare(state, report.binding.attempt_id, report.report_id, source)
        .await
        .map(|_| ())
}
use super::git_grant::workspaces::submodules::pin_update::candidate::bind_locked as pin_bind_locked;
async fn record_only(
    state: &AppState,
    node: &AuthenticatedNode,
    report: &ResultReport,
) -> Result<(Receipt, bool), AppError> {
    validate(report)?;
    let binding = &report.binding;
    let SessionIdentity::Remote { node_id, .. } = binding.session else {
        return Err(conflict());
    };
    if node.id() != node_id {
        return Err(AppError::Forbidden("result node mismatch".into()));
    }
    let bytes = canonical(report)?;
    let digest = result_record::report_digest(report).map_err(|_| conflict())?;
    let mut tx = state.store.pool.begin().await.map_err(db)?;
    sqlx::query("SET LOCAL lock_timeout='2s'")
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    sqlx::query("SET LOCAL statement_timeout='3s'")
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    crate::milestones::fence(&mut tx, binding.attempt_id).await?;
    crate::result_media::presentation::lock_budgets(&mut tx, binding.attempt_id).await?;
    crate::worker_api::lock_current_node(&mut tx, node).await?;
    let view =
        authority::load_locked(state, &mut tx, &binding.session, Policy::IdentityOnly).await?;
    if view.kind != Kind::ProfiledV1
        || view.offer_id != binding.offer_id
        || view.launch_manifest_digest.as_ref() != Some(&binding.launch_manifest_digest)
        || view.execution_spec_digest != binding.execution_spec_digest.as_str()
        || !view.stopped
    {
        return Err(conflict());
    }
    let terminal = origin::load_locked(
        &mut tx,
        node_id,
        binding,
        view.grant_id.ok_or_else(conflict)?,
        true,
    )
    .await?;
    terminal.require_report(report)?;
    let stopped = terminal.stopped_receipt();
    let origin_pin = terminal.pin();
    if !matches!(view.stop.as_ref(),Some(crate::execution::profiled::Stop::Stopped{receipt}) if *receipt==terminal.artifact()?)
    {
        return Err(conflict());
    }
    let (artifact_id, spec) = load_outcome_locked(&mut tx, binding, view.project_id).await?;
    let existing=sqlx::query("SELECT * FROM profiled_result_reports WHERE report_id=$1 OR(node_id=$2 AND operation_id=$3)")
        .bind(report.report_id).bind(node_id).bind(report.operation_id).fetch_all(&mut *tx).await.map_err(db)?;
    if !existing.is_empty() {
        if existing.len() != 1 {
            return Err(conflict());
        }
        let receipt = replay_locked(
            &mut tx,
            &existing[0],
            report,
            &bytes,
            &digest,
            &terminal,
            &spec.outcome_artifact,
        )
        .await?;
        let checkpoint =
            crate::task_workspace_resume::checkpoint_required(&mut tx, binding.attempt_id).await?;
        if !checkpoint {
            retained_source::bind_locked(&mut tx, report, &spec).await?;
            pin_bind_locked(&mut tx, state, report.report_id).await?;
        }
        tx.commit().await.map_err(db)?;
        return Ok((receipt, checkpoint));
    }
    if !view.holds_task {
        return Err(conflict());
    }
    let (head, retry_chosen) =
        aq_profiled_state::result_reads::correction_head(&mut tx, binding.attempt_id)
            .await
            .map_err(db)?;
    if retry_chosen || report.supersedes != head {
        return Err(conflict());
    }
    if !report.source_receipt_ids.is_empty() {
        let missing: Vec<Uuid> = sqlx::query_scalar(
            "SELECT id FROM unnest($1::uuid[]) id
             WHERE NOT EXISTS(SELECT 1 FROM source_transfers
                 WHERE import_operation_id=id AND attempt_id=$2 AND node_id=$3)",
        )
        .bind(&report.source_receipt_ids)
        .bind(binding.attempt_id)
        .bind(node_id)
        .fetch_all(&mut *tx)
        .await
        .map_err(db)?;
        if !missing.is_empty() {
            tracing::warn!(report_id = %report.report_id, attempt_id = %binding.attempt_id,
                source_receipt_ids = ?missing, "result names unknown source import operations");
        }
    }
    require_report_capacity_locked(&mut tx, binding.attempt_id, bytes.len()).await?;
    let now = u64::try_from((state.clock)().timestamp_millis()).map_err(|_| conflict())?;
    let receipt = Receipt {
        schema_version: 1,
        operation_id: report.operation_id,
        report_id: report.report_id,
        binding: binding.clone(),
        report_digest: digest.clone(),
        expected_outcome: spec.outcome_artifact.clone(),
        stopped_receipt: stopped.artifact().map_err(|_| AppError::Internal)?,
        recorded_at_ms: now,
        disposition: Disposition::Recorded,
    };
    receipt.validate_for(report).map_err(|_| conflict())?;
    origin_pin.writer(&mut tx).await?;
    let sql = if origin_pin.kind == "legacy_prepare_v1" {
        "INSERT INTO profiled_result_reports(report_id,attempt_id,node_id,operation_id,supersedes,report_bytes,report_digest,receipt_bytes,outcome_artifact_id) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9)"
    } else {
        "INSERT INTO profiled_result_reports(report_id,attempt_id,node_id,operation_id,supersedes,report_bytes,report_digest,receipt_bytes,outcome_artifact_id,result_origin_kind,origin_execution_receipt_digest,origin_stopped_ack_bytes_digest) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12)"
    };
    let mut insert = sqlx::query(sql)
        .bind(report.report_id)
        .bind(binding.attempt_id)
        .bind(node_id)
        .bind(report.operation_id)
        .bind(report.supersedes)
        .bind(&bytes)
        .bind(digest.as_str())
        .bind(canonical(&receipt)?)
        .bind(artifact_id);
    if origin_pin.kind != "legacy_prepare_v1" {
        insert = insert
            .bind(origin_pin.kind)
            .bind(&origin_pin.execution)
            .bind(&origin_pin.stopped_ack_bytes);
    }
    insert.execute(&mut *tx).await.map_err(db)?;
    crate::result_media::presentation::attach(state, &mut tx, report.report_id, binding.attempt_id)
        .await?;
    sqlx::query("SELECT pin_result_feedback_revision($1)")
        .bind(report.report_id)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    sqlx::query(if head.is_some() {
        "UPDATE profiled_result_heads SET report_id=$2 WHERE attempt_id=$1"
    } else {
        "INSERT INTO profiled_result_heads(attempt_id,report_id) VALUES($1,$2)"
    })
    .bind(binding.attempt_id)
    .bind(report.report_id)
    .execute(&mut *tx)
    .await
    .map_err(db)?;
    let checkpoint = !view.revoked
        && view.cancellation_id.is_none()
        && super::settlement::settle_workspace_checkpoint_locked(&mut tx, &receipt).await?;
    if !checkpoint {
        retained_source::bind_locked(&mut tx, report, &spec).await?;
        pin_bind_locked(&mut tx, state, report.report_id).await?;
    }
    tx.commit().await.map_err(db)?;
    Ok((receipt, checkpoint))
}
async fn replay_locked(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    old: &sqlx::postgres::PgRow,
    report: &ResultReport,
    bytes: &[u8],
    digest: &aq_admission::Digest,
    terminal: &origin::ResultOrigin,
    expected_outcome: &aq_admission::ArtifactRef,
) -> Result<Receipt, AppError> {
    let binding = &report.binding;
    let SessionIdentity::Remote { node_id, .. } = binding.session else {
        return Err(conflict());
    };
    if old.get::<Uuid, _>("report_id") != report.report_id
        || old.get::<Uuid, _>("attempt_id") != binding.attempt_id
        || old.get::<Uuid, _>("node_id") != node_id
        || old.get::<Uuid, _>("operation_id") != report.operation_id
        || old.get::<Vec<u8>, _>("report_bytes") != bytes
        || old.get::<String, _>("report_digest") != digest.as_str()
    {
        return Err(conflict());
    }
    terminal.pin().require_row(tx, old).await?;
    let receipt = result_record::decode_receipt(&old.get::<Vec<u8>, _>("receipt_bytes"), report)
        .map_err(|_| AppError::Internal)?;
    if receipt.expected_outcome != *expected_outcome
        || receipt.stopped_receipt
            != terminal
                .stopped_receipt()
                .artifact()
                .map_err(|_| AppError::Internal)?
    {
        return Err(AppError::Internal);
    }
    Ok(receipt)
}
async fn require_report_capacity_locked(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    attempt: Uuid,
    incoming: usize,
) -> Result<(), AppError> {
    let (count,used):(i64,i64)=sqlx::query_as("SELECT count(*),COALESCE(sum(octet_length(report_bytes)),0)::BIGINT FROM profiled_result_reports WHERE attempt_id=$1")
        .bind(attempt).fetch_one(&mut **tx).await.map_err(db)?;
    if count >= 64
        || used
            .checked_add(incoming as i64)
            .is_none_or(|n| n > 4_194_304)
    {
        return Err(AppError::PayloadTooLarge(
            "result report retention quota exhausted".into(),
        ));
    }
    Ok(())
}
async fn load_outcome_locked(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    binding: &aq_admission::LaunchBinding,
    project: Uuid,
) -> Result<(Uuid, aq_admission::execution_spec::ProfiledExecutionSpec), AppError> {
    let launch = sqlx::query(
        "SELECT execution_spec,launch_manifest FROM profiled_launches WHERE attempt_id=$1",
    )
    .bind(binding.attempt_id)
    .fetch_one(&mut **tx)
    .await
    .map_err(db)?;
    let spec = aq_admission::execution_spec::decode_profiled_spec(&canonical(
        &launch.get::<serde_json::Value, _>("execution_spec"),
    )?)
    .map_err(|_| conflict())?;
    let manifest: aq_session_protocol::LaunchManifest =
        serde_json::from_value(launch.get("launch_manifest")).map_err(|_| AppError::Internal)?;
    if spec.outcome_artifact != manifest.bindings.outcome {
        return Err(conflict());
    }
    let artifact_id:Uuid=sqlx::query_scalar("SELECT a.artifact_id FROM admission_artifacts a JOIN profiled_launch_artifacts l USING(artifact_id) WHERE l.attempt_id=$1 AND a.owner_kind='outcome' AND a.owner_key=$2 AND a.descriptor->'artifact'=$3 ORDER BY a.artifact_id LIMIT 1")
        .bind(binding.attempt_id).bind(project.to_string()).bind(serde_json::to_value(&spec.outcome_artifact).map_err(|_|AppError::Internal)?)
        .fetch_optional(&mut **tx).await.map_err(db)?.ok_or_else(conflict)?;
    let outcome = artifacts::load_locked(tx, artifact_id).await?;
    if outcome.owner != artifacts::OwnerKind::Outcome
        || outcome.project_id != project
        || outcome.descriptor.kind != ArtifactKind::Outcome
        || outcome.descriptor.artifact != spec.outcome_artifact
    {
        return Err(conflict());
    }
    let definition = aq_admission::outcome::decode(&outcome.bytes).map_err(|_| conflict())?;
    definition.validate_against(&spec).map_err(|_| conflict())?;
    Ok((artifact_id, spec))
}
/// Validated retained owner facts, never an eligibility or current execution
/// permit. Callers authenticate/project-scope independently and keep this same
/// transaction when relying on the report-head snapshot for another admission.
pub use aq_dashboard_contract::result_metadata::ResultOrigin as RecordedOrigin;
pub struct RecordedResult {
    /// Validated historical origin only; no eligibility or release authority.
    pub origin: RecordedOrigin,
    pub report: ResultReport,
    pub receipt: Receipt,
    pub receipt_artifact: aq_admission::ArtifactRef,
    pub spec: aq_admission::execution_spec::ProfiledExecutionSpec,
    pub outcome: aq_admission::outcome::ExpectedOutcomeDefinition,
    pub outcome_descriptor: aq_admission::RetainedArtifact,
    pub head_report_id: Uuid,
    pub is_current_report_head: bool,
    /// Stopped before the agent's first turn and left nothing, or ended by a
    /// provider limit ([`aq_machine_control::launch_failure`]): closed like a non-start.
    pub launch_failed: bool,
}
/// Historical read under common node/attempt locks. No current machine
/// credential, launch allowlist or fresh node incarnation is required. The
/// originally recorded Started/Stopped/spec/outcome owners remain exact.
pub async fn load_locked(
    state: &AppState,
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    report_id: Uuid,
) -> Result<RecordedResult, AppError> {
    if report_id.is_nil() {
        return Err(AppError::BadRequest("invalid report identity".into()));
    }
    let Stored {
        row,
        report,
        receipt,
        node_id,
    } = aq_profiled_state::result_reads::read_report(tx, report_id)
        .await
        .map_err(db)?
        .ok_or_else(|| AppError::NotFound("recorded result not found".into()))?;
    let view =
        authority::load_locked(state, tx, &report.binding.session, Policy::IdentityOnly).await?;
    if view.kind != Kind::ProfiledV1
        || view.offer_id != report.binding.offer_id
        || view.launch_manifest_digest.as_ref() != Some(&report.binding.launch_manifest_digest)
        || view.execution_spec_digest != report.binding.execution_spec_digest.as_str()
        || !view.stopped
    {
        return Err(AppError::Internal);
    }
    let terminal = origin::load_locked(
        tx,
        node_id,
        &report.binding,
        view.grant_id.ok_or(AppError::Internal)?,
        false,
    )
    .await?;
    terminal.require_report(&report)?;
    let pin = terminal.pin();
    pin.require_row(tx, &row).await?;
    if receipt.stopped_receipt != terminal.artifact()?
        || !matches!(view.stop.as_ref(),Some(crate::execution::profiled::Stop::Stopped{receipt:reference}) if reference==&receipt.stopped_receipt)
    {
        return Err(AppError::Internal);
    }
    let result_origin = RecordedOrigin::from_kind(pin.kind).ok_or(AppError::Internal)?;
    let scope = (view.project_id, view.task_id);
    let (binding, spec) = aq_profiled_state::result_reads::read_launch(tx, &report.binding, scope)
        .await
        .map_err(db)?;
    let artifact_id: Uuid = row.get("outcome_artifact_id");
    let linked:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM profiled_launch_artifacts WHERE attempt_id=$1 AND artifact_id=$2)").bind(binding.attempt_id).bind(artifact_id).fetch_one(&mut **tx).await.map_err(db)?;
    let retained = artifacts::load_locked(tx, artifact_id).await?;
    if !linked
        || retained.owner != artifacts::OwnerKind::Outcome
        || retained.project_id != view.project_id
        || retained.descriptor.kind != ArtifactKind::Outcome
        || retained.descriptor.artifact != spec.outcome_artifact
        || receipt.expected_outcome != spec.outcome_artifact
    {
        return Err(AppError::Internal);
    }
    let outcome = aq_admission::outcome::decode(&retained.bytes).map_err(|_| AppError::Internal)?;
    outcome
        .validate_against(&spec)
        .map_err(|_| AppError::Internal)?;
    let head = aq_profiled_state::result_reads::head_report(tx, binding.attempt_id);
    let head_report_id = head.await.map_err(db)?.ok_or(AppError::Internal)?;
    let receipt_artifact = receipt.artifact(&report).map_err(|_| AppError::Internal)?;
    let launch_failed = aq_machine_control::launch_failure::report_failed(tx, report.report_id)
        .await
        .map_err(db)?;
    Ok(RecordedResult {
        launch_failed,
        origin: result_origin,
        is_current_report_head: head_report_id == report.report_id,
        head_report_id,
        report,
        receipt,
        receipt_artifact,
        spec,
        outcome,
        outcome_descriptor: retained.descriptor,
    })
}
#[cfg(feature = "test-support")]
pub async fn test_load_retained(
    state: &AppState,
    report_id: Uuid,
) -> Result<serde_json::Value, AppError> {
    let mut tx = state.store.pool.begin().await.map_err(db)?;
    let loaded = load_locked(state, &mut tx, report_id).await?;
    let value = serde_json::json!({"report":loaded.report,"receipt":loaded.receipt,"receipt_artifact":loaded.receipt_artifact,"spec":loaded.spec,"outcome":loaded.outcome,"outcome_descriptor":loaded.outcome_descriptor,"head_report_id":loaded.head_report_id,"is_current_report_head":loaded.is_current_report_head});
    tx.commit().await.map_err(db)?;
    Ok(value)
}

pub fn routes(state: AppState) -> axum::Router<AppState> {
    axum::Router::new()
        .route("/v1/worker/profiled/results", axum::routing::post(report))
        .layer(axum::extract::DefaultBodyLimit::max(
            result_record::MAX_BYTES,
        ))
        .with_state(state)
}
async fn report(
    axum::extract::State(state): axum::extract::State<AppState>,
    headers: axum::http::HeaderMap,
    claim: Option<axum::Extension<crate::admission::uploads::UploadClaim>>,
    crate::admin_api::ApiJson(request): crate::admin_api::ApiJson<ResultReport>,
) -> Result<axum::response::Response, AppError> {
    let attempt = Some(request.binding.attempt_id);
    crate::admission::uploads::claim(claim, Some(request.identity.node_id), attempt);
    let node = crate::delegated_permits::runtime::authenticate_runner(
        &state,
        &headers,
        aq_admission_sandbox::sandbox::RunnerOperation::ReportResult,
        None,
    )
    .await?;
    crate::delegated_permits::runtime::require_binding(&node, &request.binding)?;
    crate::delegated_permits::runtime::require_binding(&node, &request.stop.binding)?;
    let receipt = record_pushed(&state, &node, &request, &headers).await?;
    crate::delegated_permits::receipts::result(&node, &request, receipt)
}
