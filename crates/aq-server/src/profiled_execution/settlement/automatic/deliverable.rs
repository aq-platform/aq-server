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
    state: &AppState,
    tx: &mut Transaction<'_, Postgres>,
    r: &results::RecordedResult,
    correction: bool,
) -> Result<Option<Undeliverable>> {
    let success = correction || outcome_acceptable(r.report.outcome);
    let source = if correction || !success {
        None
    } else {
        source_locked(tx, r).await?
    };
    let expects_source = r.outcome.kind == OutcomeKind::SourceChangeReviewed;
    let evidence = ResultEvidence {
        success,
        // A result that changed nothing has no source to receipt (P54).
        source_retained: correction || source.is_some() || changed_nothing(&r.report),
        claims_source: !r.report.source_receipt_ids.is_empty(),
        expects_source,
    };
    if let Err(cause) = decisions::deliverable(evidence) {
        return Ok(Some(cause));
    }
    let facts = refresh_stopped_facts_locked(state, tx, r).await?;
    if !facts.effects_quiescent {
        return Ok(Some(Undeliverable::EffectsUnknown));
    }
    if let Some(head) = source {
        let base = aq_machine_control::lineage_base(
            tx,
            r.spec.task.task_id,
            &r.spec.source.resolved_object.hex,
        )
        .await?;
        if base.as_deref() != Some(&head)
            && merged_locked(tx, r).await?.is_none()
            && !aq_delivery::retained_publication::exact_published(tx, r.report.report_id, &head)
                .await
                .map_err(db)?
            && !repair_published(tx, r, &head).await?
        {
            return Ok(Some(Undeliverable::DeliveryMissing));
        }
    }
    Ok(None)
}

async fn repair_published(
    tx: &mut Transaction<'_, Postgres>,
    r: &results::RecordedResult,
    head: &str,
) -> Result<bool> {
    let task = r.spec.task.task_id;
    let alias: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM delivery_git_grants WHERE attempt_id=$1 AND task_ref<>$2)",
    )
    .bind(r.report.binding.attempt_id)
    .bind(aq_delivery::commands::task_branch(task))
    .fetch_one(&mut **tx)
    .await
    .map_err(db)?;
    if !alias {
        return Ok(false);
    }
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM delivery_repairs WHERE repair_task=$1 AND repair_result=$2
                       AND project_id=$3 AND published_head=$4)",
    )
    .bind(task)
    .bind(r.report.report_id)
    .bind(r.spec.lifecycle.project_id)
    .bind(head)
    .fetch_one(&mut **tx)
    .await
    .map_err(db)
}

pub(crate) async fn source_locked(
    tx: &mut Transaction<'_, Postgres>,
    r: &results::RecordedResult,
) -> Result<Option<String>> {
    if let Some(pushed) = aq_delivery::git_grant::pushed_of(&mut **tx, r.report.report_id)
        .await
        .map_err(db)?
    {
        return Ok(Some(pushed.head));
    }
    Ok(crate::source_retention::first_confirmed_locked(tx, r)
        .await?
        .map(|(_, source)| source.receipt.source.hex))
}

pub(in super::super) async fn merged_locked(
    tx: &mut Transaction<'_, Postgres>,
    r: &results::RecordedResult,
) -> Result<Option<Value>> {
    sqlx::query_scalar(
        "SELECT COALESCE(
           (SELECT to_jsonb(m) FROM delivery_merge_evidence m
             WHERE result_id=$1 AND attempt_id=$2 AND task_id=$3 AND project_id=$4
             ORDER BY observed_at_ms DESC,operation_id LIMIT 1),
           (SELECT evidence FROM delivery_ancestry_receipts
             WHERE report_id=$1 AND attempt_id=$2 AND task_id=$3 AND repository_id=$5))",
    )
    .bind(r.report.report_id)
    .bind(r.report.binding.attempt_id)
    .bind(r.spec.task.task_id)
    .bind(r.spec.lifecycle.project_id)
    .bind(r.spec.source.repository_id)
    .fetch_one(&mut **tx)
    .await
    .map_err(db)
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
    let settled = if cause.awaits_evidence() {
        Settled::Pending
    } else {
        Settled::NotDeliverable
    };
    if prior.is_some_and(|s| {
        s.disposition == AutoDisposition::Held
            && s.reason.as_deref() == Some(NOT_DELIVERABLE)
            && s.evidence["cause"] == cause.as_str()
    }) {
        tx.commit().await.map_err(db)?;
        return Ok(settled);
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
    Ok(settled)
}
