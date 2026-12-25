//! The checkpoint evaluator supplies the acceptance. The ordinary completion
//! owner supplies the stopped result, effect and source fences and Graph CAS.
use super::*;
use crate::checkpoint_feedback::recovery::{self, Key};

pub(super) fn key(row: &sqlx::postgres::PgRow) -> Option<Key> {
    let evidence: Value = row.get("evidence");
    let checkpoint = &evidence["checkpoint"];
    Some(Key {
        decision: checkpoint["decision_id"].as_str()?.parse().ok()?,
        revision: checkpoint["answer_revision"].as_i64()?,
    })
}

pub(crate) async fn complete(state: &AppState, key: Key, report: Uuid) -> Result<()> {
    let (mut tx, r, existing, fenced) = playbook_locked(state, report, false, false, None).await?;
    if let Some(row) = &existing {
        let prior = status(row)?;
        if prior.disposition == AutoDisposition::Possible && self::key(row) == Some(key) {
            // Reconcile a write already allowed to cross the Graph boundary.
            // An authoritative absence re-enters the fences before resending.
            dispatch(state, tx, row, &r).await?;
            return Ok(());
        }
        if !matches!(
            prior.disposition,
            AutoDisposition::Held | AutoDisposition::Prepared
        ) || prior.reason.as_deref().is_some_and(terminal_conflict)
        {
            return Ok(());
        }
    }
    if !fenced {
        return Ok(());
    }
    let Some(checkpoint) = evidence(state, &mut tx, &r, key).await? else {
        tx.commit().await.map_err(db)?;
        return Ok(());
    };
    let saved = json!({"policy_actor": ACTOR, "decided_by": "playbook",
        "decision": "checkpoint_approved", "report": r.receipt_artifact, "checkpoint": checkpoint});
    // The acceptance is for the task content pinned by the report. The
    // guarded Graph CAS refuses a task whose bound version has since moved.
    let row = if existing
        .as_ref()
        .is_some_and(|row| row.get::<String, _>("disposition") == "prepared")
    {
        sqlx::query(
            "UPDATE profiled_auto_settlements SET evidence=$2 WHERE report_id=$1 RETURNING *",
        )
        .bind(report)
        .bind(saved)
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?
    } else {
        prepare_locked(
            state,
            &mut tx,
            &r,
            &r.spec.task,
            saved,
            now(state)?,
            "Owner checkpoint",
        )
        .await?
    };
    dispatch(state, tx, &row, &r).await?;
    Ok(())
}

pub(super) async fn evidence(
    state: &AppState,
    tx: &mut Transaction<'_, Postgres>,
    r: &results::RecordedResult,
    key: Key,
) -> Result<Option<Value>> {
    let attempt = r.report.binding.attempt_id;
    let authority =
        authority::load_locked(state, tx, &r.report.binding.session, Policy::IdentityOnly).await?;
    if !r.is_current_report_head
        || r.launch_failed
        || !authority.holds_task
        || !authority.stopped
        || authority.revoked
        || authority.cancellation_id.is_some()
        || crate::task_workspace_resume::checkpoint_required(tx, attempt).await?
    {
        return Ok(None);
    }
    let project = crate::project_bindings::current_locked(tx, r.spec.lifecycle.project_id).await?;
    let generation = aq_delivery::git_grant::current_binding_generation(
        &mut **tx,
        r.spec.source.repository_id,
        r.spec.source.repository_binding_generation,
    )
    .await
    .map_err(db)?;
    if !project.binding.enabled
        || project.binding.graph_workspace_id != r.spec.task.workspace_id
        || project.binding.repository_id != r.spec.source.repository_id
        || project.binding.repository_binding_generation != generation
        || aq_profiled_state::result_reads::owner_settled(tx, attempt)
            .await
            .map_err(db)?
    {
        return Ok(None);
    }
    let Some(head) = deliverable::source_locked(tx, r).await? else {
        return Ok(None);
    };
    let Some(evidence) = recovery::settlement_evidence(state, tx, key, r, &head).await? else {
        return Ok(None);
    };
    let blocked: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM profiled_stopped_dispositions WHERE attempt_id=$1)
           OR EXISTS(SELECT FROM profiled_task_completions WHERE attempt_id=$1)
           OR EXISTS(SELECT FROM question_decisions d JOIN question_checkpoints c USING(decision_id)
                     WHERE d.task_id=$2 AND c.report_id=$3 AND (
                        d.state='pending' OR (d.state='answered' AND (d.created_at_ms,d.decision_id) >
                         (SELECT created_at_ms,decision_id FROM question_decisions WHERE decision_id=$4))))
           OR EXISTS(SELECT FROM review_subjects s JOIN human_decision_requests d USING(subject_digest)
                     WHERE s.report_id=$3 AND d.state='pending')",
    ).bind(attempt).bind(r.spec.task.task_id).bind(r.report.report_id).bind(key.decision)
     .fetch_one(&mut **tx).await.map_err(db)?;
    if blocked
        || independent::recorded(tx, r.report.report_id)
            .await?
            .is_some()
        || reviewed_revision::receipt(tx, r.report.report_id)
            .await?
            .is_some()
        || deliverable::refusal(state, tx, r, false).await?.is_some()
        || !crate::task_workspace_delivery::gate(state, tx, r, false).await?
    {
        return Ok(None);
    }
    Ok(Some(evidence))
}
