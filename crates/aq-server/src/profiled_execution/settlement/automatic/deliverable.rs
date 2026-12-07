//! The guard in front of every playbook completion ([`super::complete_at`]):
//! the first `work.complete`, a replay after a lost answer, a run redriven
//! after `playbook.driver.recover`, and the merged-ancestry settlement all
//! pass through it. A result whose process did not succeed, or that has no
//! source receipt, never completes its task: the result is held with
//! [`NOT_DELIVERABLE`] and the attempt keeps the task.
use super::*;
use aq_admission::outcome::OutcomeKind;
use aq_playbook_domain::delivery_decisions::{
    self as decisions, NOT_DELIVERABLE, ResultEvidence, Undeliverable,
};

/// Why `r` may not complete its task, if it may not.
pub(super) async fn refusal(
    tx: &mut Transaction<'_, Postgres>,
    r: &results::RecordedResult,
) -> Result<Option<Undeliverable>> {
    let pushed = aq_delivery::git_grant::pushed_of(&mut **tx, r.report.report_id)
        .await
        .map_err(db)?
        .is_some();
    let evidence = ResultEvidence {
        success: outcome_acceptable(r.report.outcome),
        source_receipts: r.report.source_receipt_ids.len(),
        pushed,
        expects_source: r.outcome.kind == OutcomeKind::SourceChangeReviewed,
    };
    Ok(decisions::deliverable(evidence).err())
}

/// Whether the guard decides for a settlement in state `prior`: every state
/// that could still dispatch a completion. A possibly dispatched row is
/// replayed regardless of the fences, so it is guarded regardless of them;
/// a final row (confirmed, rework, a terminal Graph conflict) is left as is.
pub(super) fn guards(prior: Option<&AutoSettlement>, fenced: bool) -> bool {
    match prior.map(|s| (s.disposition, s.reason.as_deref())) {
        Some((AutoDisposition::Possible, _)) => true,
        Some((AutoDisposition::Held, reason)) => fenced && !reason.is_some_and(terminal_conflict),
        Some((AutoDisposition::Prepared, _)) | None => fenced,
        Some(_) => false,
    }
}

/// Holds `r` with [`NOT_DELIVERABLE`] in the settlement row and the delivery
/// decision, in one transaction, and logs the refusal with the result and
/// its cause. Idempotent: a result already held for this reason is answered
/// again without a write.
pub(super) async fn hold(
    state: &AppState,
    mut tx: Transaction<'_, Postgres>,
    r: &results::RecordedResult,
    prior: Option<&AutoSettlement>,
    cause: Undeliverable,
) -> Result<Settled> {
    let report_id = r.report.report_id;
    if prior.is_some_and(|s| {
        s.disposition == AutoDisposition::Held && s.reason.as_deref() == Some(NOT_DELIVERABLE)
    }) {
        tx.commit().await.map_err(db)?;
        return Ok(Settled::NotDeliverable);
    }
    let (task, attempt, time) = (
        r.spec.task.task_id,
        r.report.binding.attempt_id,
        now(state)?,
    );
    let evidence = json!({"policy_actor": ACTOR, "decided_by": "playbook", "decision": "work.complete",
        "refused": NOT_DELIVERABLE, "cause": cause.as_str(), "process_outcome": r.report.outcome,
        "source_receipt_ids": r.report.source_receipt_ids.len(), "report": r.receipt_artifact});
    let recorded = graph_completion::record_noncompletion(
        &mut tx,
        report_id,
        attempt,
        (ACTOR, "held", NOT_DELIVERABLE),
        &evidence,
        time,
    )
    .await
    .map_err(db)?;
    if recorded.is_none() {
        // A prepared or possibly dispatched row: its frozen payload stays, unsent.
        sqlx::query("UPDATE profiled_auto_settlements SET disposition='held',reason=$2,evidence=evidence||$3,updated_at_ms=$4,next_graph_check_at_ms=NULL WHERE report_id=$1")
            .bind(report_id).bind(NOT_DELIVERABLE).bind(&evidence).bind(time)
            .execute(&mut *tx).await.map_err(db)?;
    }
    decisions::hold_not_deliverable(&mut tx, task, report_id, time)
        .await
        .map_err(|_| crate::error::AppError::Internal)?;
    tx.commit().await.map_err(db)?;
    tracing::warn!(
        target: "aq.delivery.finding",
        finding = NOT_DELIVERABLE,
        result = %report_id,
        %task,
        %attempt,
        cause = cause.as_str(),
        process_outcome = ?r.report.outcome,
        source_receipts = r.report.source_receipt_ids.len(),
        prior = ?prior.map(|s| s.disposition),
        "delivery playbook refused to complete a task from a result that is not deliverable; the task stays held"
    );
    Ok(Settled::NotDeliverable)
}
