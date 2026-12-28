use super::*;
use aq_admission::{SourceAdmission, transport::ResultReport};

/// Actual source-owner acknowledgement retained after the public Git import.
/// This records historical retention, not current physical availability or B2
/// eligibility. Caller holds common node/attempt locks before this transfer row.
pub struct RecordedSourceConfirmation {
    pub manifest: TransferManifest,
    pub receipt: CentralRetentionReceipt,
    pub acknowledgement: Value,
}
/// Resolve an actual import operation, never a worker's unverified receipt ID.
/// No current machine credential is needed to read this historical owner record.
pub async fn load_confirmed_locked(
    tx: &mut Transaction<'_, Postgres>,
    operation: Uuid,
    recorded: &crate::profiled_execution::results::RecordedResult,
) -> Result<RecordedSourceConfirmation> {
    load_for_report_locked(tx, operation, &recorded.report, &recorded.spec.source).await
}

async fn load_for_report_locked(
    tx: &mut Transaction<'_, Postgres>,
    operation: Uuid,
    report: &ResultReport,
    source: &SourceAdmission,
) -> Result<RecordedSourceConfirmation> {
    if !report.source_receipt_ids.contains(&operation) {
        return Err(conflict(
            "source receipt is not pinned by the recorded result",
        ));
    }
    load_for_binding_locked(
        tx,
        operation,
        &report.binding,
        report.identity.node_id,
        source,
    )
    .await
}

/// The newest server-confirmed checkpoint the attempt's worker retained, for a
/// stopped attempt that has no result report to pin its receipts (a worker
/// that freed its slot without reporting). The same owner-row, receipt and
/// acknowledgement checks as a pinned receipt apply; none is a worker claim.
pub(crate) async fn latest_for_attempt_locked(
    tx: &mut Transaction<'_, Postgres>,
    binding: &aq_admission::LaunchBinding,
    source: &SourceAdmission,
) -> Result<Option<RecordedSourceConfirmation>> {
    let aq_session_protocol::SessionIdentity::Remote { node_id, .. } = binding.session else {
        return Ok(None);
    };
    let operations: Vec<Uuid> = sqlx::query_scalar(
        "SELECT import_operation_id FROM source_transfers
         WHERE attempt_id=$1 AND node_id=$2 AND state='retained'
         ORDER BY updated_at DESC, transfer_id LIMIT 16",
    )
    .bind(binding.attempt_id)
    .bind(node_id)
    .fetch_all(&mut **tx)
    .await
    .map_err(internal)?;
    for operation in operations {
        match load_for_binding_locked(tx, operation, binding, node_id, source).await {
            Ok(confirmed) => return Ok(Some(confirmed)),
            Err(AppError::Conflict(_)) => continue,
            Err(error) => return Err(error),
        }
    }
    Ok(None)
}

/// Only a fully acknowledged live checkpoint can supersede the launch export
/// on loss. Finalization and loss take the same attempt lock, so the accepted
/// set is stable once the lost release exists.
pub(crate) async fn lost_checkpoint(
    conn: &mut sqlx::PgConnection,
    predecessor: Uuid,
) -> Result<Option<LostCheckpoint>> {
    let row = sqlx::query(
        "SELECT a.task_id,t.import_operation_id,t.node_id,l.launch_binding,l.execution_spec->'source' AS source,
                EXISTS(SELECT FROM source_retention_releases r WHERE r.transfer_id=t.transfer_id) AS releasing
         FROM lost_attempt_releases lost
         JOIN execution_attempts a USING(attempt_id)
         JOIN profiled_launches l USING(attempt_id)
         JOIN source_transfers t USING(attempt_id)
         WHERE a.attempt_id=$1 AND NOT a.holds_task
           AND t.node_id=a.node_id AND t.checkpoint_sequence IS NOT NULL AND t.state='retained'
         ORDER BY t.checkpoint_sequence DESC LIMIT 1",
    )
    .bind(predecessor)
    .fetch_optional(&mut *conn)
    .await
    .map_err(internal)?;
    let Some(row) = row else {
        return Ok(None);
    };
    if row.get::<bool, _>("releasing") {
        return Err(conflict("the latest managed checkpoint is being released"));
    }
    let launch = serde_json::from_value(row.get("launch_binding")).map_err(internal)?;
    let source = serde_json::from_value(row.get("source")).map_err(internal)?;
    let confirmed = load_for_binding_locked(
        conn,
        row.get("import_operation_id"),
        &launch,
        row.get("node_id"),
        &source,
    )
    .await?;
    Ok(Some(LostCheckpoint {
        task_id: row.get("task_id"),
        project_id: source.project_id,
        receipt: confirmed.receipt,
    }))
}

pub(crate) struct LostCheckpoint {
    pub(crate) task_id: Uuid,
    project_id: Uuid,
    pub(crate) receipt: CentralRetentionReceipt,
}

impl LostCheckpoint {
    pub(crate) fn matches_export(
        &self,
        request: &aq_profiled_state::source_export::Request,
    ) -> bool {
        request.project_id == self.project_id
            && request.base == self.receipt.source
            && request.source_retention_handle == self.receipt.retention_handle
            && request.repository_id == self.receipt.repository_id
            && request.binding_generation == self.receipt.binding_generation
    }
}

async fn load_for_binding_locked(
    conn: &mut sqlx::PgConnection,
    operation: Uuid,
    binding: &aq_admission::LaunchBinding,
    node: Uuid,
    source: &SourceAdmission,
) -> Result<RecordedSourceConfirmation> {
    let row = sqlx::query("SELECT transfer_id,node_id,attempt_id,repository_id,artifact_id,manifest,state,receipt,central_receipt
         FROM source_transfers WHERE import_operation_id=$1 AND attempt_id=$2 AND node_id=$3 FOR SHARE")
        .bind(operation).bind(binding.attempt_id).bind(node)
        .fetch_optional(conn).await.map_err(internal)?
        .ok_or_else(|| conflict("source owner acknowledgement is unavailable"))?;
    if row.get::<String, _>("state") != "retained" {
        return Err(conflict("source owner acknowledgement is not retained"));
    }
    let manifest: TransferManifest =
        serde_json::from_value(row.get("manifest")).map_err(internal)?;
    manifest.validate().map_err(internal)?;
    let missing_receipt = || conflict("source owner acknowledgement is incomplete");
    let receipt: CentralRetentionReceipt = serde_json::from_value(
        row.get::<Option<Value>, _>("receipt")
            .ok_or_else(missing_receipt)?,
    )
    .map_err(internal)?;
    receipt.validate().map_err(internal)?;
    let acknowledgement = row
        .get::<Option<Value>, _>("central_receipt")
        .ok_or_else(missing_receipt)?;
    let confirmation = RecordedSourceConfirmation {
        manifest,
        receipt,
        acknowledgement,
    };
    confirmation.validate(&row, operation, binding, source)?;
    Ok(confirmation)
}

impl RecordedSourceConfirmation {
    fn validate(
        &self,
        row: &sqlx::postgres::PgRow,
        operation: Uuid,
        binding: &aq_admission::LaunchBinding,
        source: &SourceAdmission,
    ) -> Result<()> {
        // Check the owner row, public acknowledgement and recorded worker result together.
        if !self.matches_assignment(row, binding) || !self.matches_source(source) {
            return Err(conflict(
                "source receipt belongs to another assignment or source",
            ));
        }
        let retained = self.matches_row(row) && self.matches_receipt(operation);
        if !retained {
            return Err(AppError::Internal);
        }
        if !self.matches_acknowledgement()? {
            return Err(AppError::Internal);
        }
        Ok(())
    }
    fn matches_assignment(
        &self,
        row: &sqlx::postgres::PgRow,
        binding: &aq_admission::LaunchBinding,
    ) -> bool {
        let aq_session_protocol::SessionIdentity::Remote {
            node_id,
            session_id,
            ..
        } = binding.session
        else {
            return false;
        };
        let manifest = &self.manifest;
        let owner = (
            row.get::<Uuid, _>("node_id"),
            row.get::<Uuid, _>("attempt_id"),
        );
        let attempt = &manifest.attempt;
        let assigned = (attempt.attempt_id, attempt.session_id, attempt.generation);
        owner == (node_id, binding.attempt_id)
            && assigned
                == (
                    binding.attempt_id,
                    session_id,
                    binding.assignment_generation,
                )
            && manifest.resolved_spec_digest == binding.execution_spec_digest.as_str()
    }
    fn matches_source(&self, source: &aq_admission::SourceAdmission) -> bool {
        let m = &self.manifest;
        let checkpoint = m.source.base.hex.bytes().any(|b| b != b'0')
            && m.checkpoint.hex.bytes().any(|b| b != b'0')
            && m.role == aq_worker_protocol::SourceRole::Checkpoint;
        let repository = m.source.repository_id == source.repository_id
            && m.source.binding_generation == source.repository_binding_generation;
        checkpoint
            && repository
            && m.source.base.hex == source.resolved_object.hex
            && m.source.base.algorithm == aq_worker_protocol::ObjectAlgorithm::Sha1
            && m.checkpoint.algorithm == aq_worker_protocol::ObjectAlgorithm::Sha1
            && source.resolved_object.format == aq_admission::ObjectFormat::Sha1
    }
    fn matches_row(&self, row: &sqlx::postgres::PgRow) -> bool {
        let m = &self.manifest;
        let stored = (
            row.get::<Uuid, _>("repository_id"),
            row.get::<Uuid, _>("transfer_id"),
            row.get::<Uuid, _>("artifact_id"),
        );
        stored == (m.source.repository_id, m.transfer_id, m.artifact_id)
    }
    fn matches_receipt(&self, operation: Uuid) -> bool {
        let m = &self.manifest;
        let r = &self.receipt;
        let transfer = (r.receipt_id, r.transfer_id, r.retention_handle);
        let repository = (r.repository_id, r.binding_generation);
        transfer == (operation, m.transfer_id, m.artifact_id)
            && repository == (m.source.repository_id, m.source.binding_generation)
            && r.source == m.checkpoint
    }
    fn matches_acknowledgement(&self) -> Result<bool> {
        use aq_delivery::source_transport::{matches_import_receipt, receiver_id};
        let acknowledgement = &self.acknowledgement;
        Ok(
            matches_import_receipt(acknowledgement, &self.receipt).map_err(internal)?
                && receiver_id(acknowledgement).is_some_and(|id| !id.is_nil()),
        )
    }
}

/// First server-confirmed source in the report's signed receipt order.
pub(crate) async fn first_confirmed_locked(
    tx: &mut Transaction<'_, Postgres>,
    recorded: &crate::profiled_execution::results::RecordedResult,
) -> Result<Option<(Uuid, RecordedSourceConfirmation)>> {
    first_for_report_locked(tx, &recorded.report, &recorded.spec.source).await
}

pub(crate) async fn first_for_report_locked(
    tx: &mut Transaction<'_, Postgres>,
    report: &ResultReport,
    source: &SourceAdmission,
) -> Result<Option<(Uuid, RecordedSourceConfirmation)>> {
    for &operation in &report.source_receipt_ids {
        match load_for_report_locked(tx, operation, report, source).await {
            Ok(source) => return Ok(Some((operation, source))),
            Err(AppError::Conflict(_)) => continue,
            Err(error) => return Err(error),
        }
    }
    Ok(None)
}
