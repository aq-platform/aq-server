//! A missed source deadline ends the lineage; it never invents a retained checkpoint.
use super::*;
use crate::profiled_execution::{results, settlement};
use sqlx::{Postgres, Transaction};

const REASON: &str = "source_unavailable";

/// The Setting `global.delivery_limits.source_reconcile_ms`: how long after
/// its report an interrupted run may lack a source receipt before its partial
/// work is given up. `None` when it is 0: the work is never given up this way.
pub(crate) async fn reconcile_window_ms(state: &AppState) -> Result<Option<i64>, AppError> {
    let (limits, _) = aq_role_settings::delivery_limits(&state.store.pool)
        .await
        .map_err(|_| AppError::Internal)?;
    let window = i64::try_from(limits.source_reconcile_ms).unwrap_or(i64::MAX);
    Ok((window != 0).then_some(window))
}

/// Driven by the installed delivery owner, including when no delivery decision
/// has reached the result. Report receipt time survives worker/server restarts.
pub async fn expire_unavailable(state: &AppState, owner: Uuid) -> Result<Vec<Uuid>, AppError> {
    let Some(window) = reconcile_window_ms(state).await? else {
        return Ok(Vec::new());
    };
    let cutoff = (state.clock)().timestamp_millis().saturating_sub(window);
    let owner = state
        .store
        .find_user(owner)
        .await
        .map_err(|_| AppError::Internal)?
        .ok_or(AppError::Internal)?;
    let mut released = Vec::new();
    let mut cursor = Uuid::nil();
    loop {
        let attempts: Vec<(Uuid, Uuid)> = sqlx::query_as(
            "SELECT a.attempt_id,head.report_id FROM execution_attempts a
         JOIN profiled_authority_hot h USING(attempt_id)
         JOIN profiled_result_heads head USING(attempt_id)
         JOIN profiled_result_reports r USING(attempt_id,report_id)
         WHERE a.holds_task AND h.state#>>'{stop,kind}'='stopped'
           AND h.state#>>'{retention,kind}' IN ('unknown','pending')
           AND (h.state->>'cancellation_id' IS NOT NULL
             OR convert_from(r.report_bytes,'UTF8')::jsonb @>
                 '{\"outcome\":\"failed\",\"stop\":{\"reason\":\"guardian_failure\"}}'::jsonb)
           AND a.attempt_id>$2
           AND (convert_from(r.receipt_bytes,'UTF8')::jsonb->>'recorded_at_ms')::bigint <= $1
         ORDER BY a.attempt_id LIMIT 16",
        )
        .bind(cutoff)
        .bind(cursor)
        .fetch_all(&state.store.pool)
        .await
        .map_err(db)?;
        if attempts.is_empty() {
            break;
        }
        for (attempt, report) in attempts {
            cursor = attempt;
            // Keep real receipts even when they make terminal abandonment refuse.
            if let Err(error) = settlement::record_replacement_facts(state, report).await {
                tracing::debug!(%attempt, ?error, "source receipt reconciliation deferred");
            }
            let request = Request {
                operation_id: Uuid::new_v5(&attempt, b"aq.source-unavailable.abandon"),
                reason: REASON.into(),
            };
            let source = Some((cutoff, window));
            match abandon_inner(state, &owner, attempt, &request, source, None).await {
                Ok(receipt) => released.push(receipt.task_id),
                Err(error) => tracing::debug!(%attempt, ?error, "source custody still protected"),
            }
        }
    }
    Ok(released)
}

pub(super) async fn record_locked(
    state: &AppState,
    tx: &mut Transaction<'_, Postgres>,
    attempt: Uuid,
    (cutoff, window): (i64, i64),
) -> Result<(), AppError> {
    let report: Uuid =
        sqlx::query_scalar("SELECT report_id FROM profiled_result_heads WHERE attempt_id=$1")
            .bind(attempt)
            .fetch_one(&mut **tx)
            .await
            .map_err(db)?;
    let r = results::load_locked(state, tx, report).await?;
    aq_profiled_state::result_reads::lock_settlement(tx, report)
        .await
        .map_err(db)?;
    let hot = aq_profiled_state::result_reads::lock_hot_state(tx, attempt)
        .await
        .map_err(db)?;
    if !r.is_current_report_head
        || r.receipt.recorded_at_ms > cutoff.max(0) as u64
        || !(hot.cancellation_id.is_some() || node_interrupted(&r.report))
    {
        return Err(conflict());
    }
    // Retained source (the task branch in aq-git) wins over source loss. This
    // also inspects the complete original effect ledger, even for a
    // cancellation with no delivery verdict.
    let facts = settlement::refresh_stopped_facts_locked(state, tx, &r).await?;
    if facts.source_retained || !facts.effects_quiescent {
        return Err(conflict());
    }
    let protected: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM source_transfers WHERE attempt_id=$1
                         AND (state='retained' OR dispatch_intent))
            OR EXISTS(SELECT FROM delivery_pushed_results WHERE attempt_id=$1)
            OR EXISTS(SELECT FROM task_holds_current WHERE task_id=$2 AND ends_on->>'on'<>'new_attempt')
            OR EXISTS(SELECT FROM task_offer_refusals WHERE task_id=$2 AND owner_gate_decision IS NOT NULL)
            OR EXISTS(SELECT FROM playbook_host_operations WHERE subject_id=$2::text AND status='running'
                         AND request#>>'{result_ready,result_id}'=$3::text)
            OR EXISTS(SELECT FROM playbook_effects WHERE receipt->>'result_id'=$3::text AND status='pending')",
    ).bind(attempt).bind(r.spec.task.task_id).bind(report)
        .fetch_one(&mut **tx).await.map_err(db)?;
    let expiry: Value = sqlx::query_scalar(&format!(
        "SELECT {EXPIRY_FACTS} FROM execution_attempts a JOIN profiled_authority_hot h USING(attempt_id)
         WHERE a.attempt_id=$1",
    )).bind(attempt).fetch_one(&mut **tx).await.map_err(db)?;
    if protected
        || expiry["owner_decision"] != false
        || expiry["publication_indeterminate"] != false
    {
        return Err(conflict());
    }
    let evidence = json!({"report":r.receipt_artifact,"stopped":r.receipt.stopped_receipt,
        "source_disposition":REASON,"reconcile_window_ms":window,
        "source_deadline_ms":r.receipt.recorded_at_ms.saturating_add(window as u64),
        "detail":"No source receipt established by the reconcile deadline; partial work is unavailable for continuation."});
    // This runs in the disposition owner's transaction, rather than the
    // automatic settlement entry point. Authorize its guarded evidence write
    // in the same transaction as the terminal disposition and claim release.
    aq_profiled_state::graph_completion::fence_transaction(tx, "aq.settlement-owner.auto.1")
        .await
        .map_err(db)?;
    aq_profiled_state::graph_completion::record_noncompletion(
        tx,
        report,
        attempt,
        ("aq.settlement.default-policy@1", "held", REASON),
        &evidence,
        (state.clock)().timestamp_millis(),
    )
    .await
    .map_err(db)?;
    // abandon_inner records the terminal disposition and releases the claim in
    // this transaction. Retention stays unknown; the old source is never reused.
    Ok(())
}

/// A typed interruption on the authenticated, exact stopped receipt (the
/// candidate query's `guardian_failure`). Claims and tool text do not establish this.
pub(crate) fn node_interrupted(report: &aq_admission::transport::ResultReport) -> bool {
    use aq_admission::transport::{ProcessOutcome, StopReason};
    matches!(report.outcome, ProcessOutcome::Failed)
        && matches!(report.stop.reason, StopReason::GuardianFailure)
}
