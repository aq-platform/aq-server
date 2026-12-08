//! The shared completion owner checks the accepted correction's basis before
//! first dispatch. In-flight Graph work retains its frozen CAS and receipt.
use super::*;
use aq_delivery::main_sync::{self, Scope};

pub(super) async fn receipt(tx: &mut PgConnection, report: Uuid) -> Result<Option<Value>> {
    aq_delivery::reviewed_revision::receipt(tx, report)
        .await
        .map_err(|_| unavailable())
}

pub(super) async fn check_basis(
    tx: &mut PgConnection,
    r: &results::RecordedResult,
    receipt: &Value,
) -> Result<()> {
    reviewed_revision_owner_gates(tx, r).await?;
    let basis = &receipt["basis"];
    let branch = basis["target"]["default_branch"]
        .as_str()
        .ok_or_else(conflict)?;
    let project = r.spec.lifecycle.project_id;
    let revision: i64 = sqlx::query_scalar(
        "SELECT revision FROM project_execution_bindings WHERE project_id=$1 FOR SHARE",
    )
    .bind(project)
    .fetch_one(&mut *tx)
    .await
    .map_err(db)?;
    let scope = Scope::new(
        project,
        r.spec.source.repository_id,
        r.spec.source.repository_binding_generation,
        &format!("refs/heads/{branch}"),
    );
    let main = main_sync::latest(tx, &scope)
        .await
        .map_err(|_| unavailable())?;
    if basis["project_revision"] != revision
        || !main.is_some_and(|sync| basis["integration"]["main_head"] == sync.head)
    {
        return Err(AppError::Conflict(
            "the reviewed delivery basis changed before settlement".into(),
        ));
    }
    Ok(())
}

pub(crate) async fn reviewed_revision_owner_gates(
    tx: &mut sqlx::PgConnection,
    r: &results::RecordedResult,
) -> Result<()> {
    let pending: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM question_decisions WHERE attempt_id=$1 AND state='pending')
             OR EXISTS(SELECT 1 FROM review_subjects s JOIN human_decision_requests d USING(subject_digest)
                       WHERE s.report_id=$2 AND d.state='pending')",
    )
    .bind(r.report.binding.attempt_id)
    .bind(r.report.report_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(db)?;
    if pending
        || crate::task_workspace_resume::checkpoint_required(tx, r.report.binding.attempt_id)
            .await?
        || r.outcome.review == aq_admission::outcome::ReviewRequirement::HumanOwner
    {
        return Err(AppError::Conflict(
            "an explicit owner decision is required".into(),
        ));
    }
    if r.report.platform_interrupted() {
        return Err(AppError::Conflict(
            "the original attempt was interrupted by the platform".into(),
        ));
    }
    Ok(())
}
