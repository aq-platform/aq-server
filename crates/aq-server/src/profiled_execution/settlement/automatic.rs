//! D3 automatic settlement: a policy actor evaluates each recorded result under
//! the retained default completion policy. The AQ row is evidence, never task
//! state; aq-graph owns completion and only its validated receipt confirms it.
//! Attempts with a Git grant are settled by the delivery playbook.
use super::{super::has_delivery_grant, facts};
use super::{completion, owner::*};
use crate::execution::{
    authority::{self, Policy, hot::HotState},
    profiled::{Effects, Retention, Stop},
};
use crate::profiled_execution::managed_review;
use crate::{AppState, error::AppError, profiled_execution::results};
use aq_admission::transport::ProcessOutcome;
use aq_delivery::commands::{GitTarget, SocketGit};
use aq_delivery::git_grant::{
    cancelled_retry_report, changed_nothing, held_report, is_retry_report,
};
use aq_machine_control::failed_checkpoint::Gap;
use aq_machine_control::holds;
use aq_playbook_domain::delivery_decisions::Settled;
use aq_profiled_state::default_policy::{self as policy, Acceptance, Delivery, Verdict};
use aq_profiled_state::graph_completion::{
    self, GRAPH_PERMISSION, RECEIPT_CONFLICT, VERSION_CONFLICT, terminal_conflict,
};
pub use aq_profiled_state::graph_completion::{AutoDisposition, AutoSettlement};
pub use aq_profiled_state::result_reads::ReplacementFacts;
use aq_profiled_state::result_reads::{
    lock_hot_state, lock_settlement, owner_settled, save_hot_state,
};
use serde_json::{Value, json};
use sqlx::{PgConnection, Postgres, Row, Transaction};
use uuid::Uuid;

pub(super) mod cancelled_retry;
pub(super) mod checkpoint;
pub(super) mod deliverable;
mod evidence_only;
pub(super) mod failed_checkpoint;
pub(crate) mod independent;
pub(super) mod publication_retry;
pub(super) mod rebase;
pub(super) mod reviewed_revision;
pub(crate) mod version_recovery;
pub(crate) use reviewed_revision::{
    observe_reviewed_overlap_task, reviewed_overlap_owner_gates, reviewed_revision_owner_gates,
};

const OWNER: &str = "aq.settlement-owner.auto.1";
const ACTOR: &str = "aq.settlement.default-policy@1";
fn status(row: &sqlx::postgres::PgRow) -> Result<AutoSettlement> {
    graph_completion::status(row).map_err(db)
}
pub(super) async fn begin(state: &AppState) -> Result<Transaction<'_, Postgres>> {
    let mut tx = state.store.pool.begin().await.map_err(db)?;
    graph_completion::fence_transaction(&mut tx, OWNER)
        .await
        .map_err(db)?;
    Ok(tx)
}
// The stopped result remains immutable even when the harness naturally exits
// before receiving the handoff. Record checkpoint rework in the same write.
pub(crate) async fn settle_workspace_checkpoint_locked(
    connection: &mut PgConnection,
    receipt: &aq_admission::result_record::Receipt,
) -> Result<bool> {
    let attempt = receipt.binding.attempt_id;
    if !crate::task_workspace_resume::checkpoint_required(connection, attempt).await? {
        return Ok(false);
    }
    graph_completion::fence_transaction(connection, OWNER)
        .await
        .map_err(db)?;
    graph_completion::record_noncompletion(
        connection,
        receipt.report_id,
        attempt,
        (ACTOR, "rework_required", crate::task_workspace_resume::REQUESTED),
        &serde_json::json!({"decided_by":"workspace_expansion","report_digest":receipt.report_digest}),
        i64::try_from(receipt.recorded_at_ms).map_err(|_| AppError::Internal)?,
    )
    .await
    .map_err(db)?
    .ok_or(AppError::Internal)?;
    Ok(true)
}

/// Only a Success report is acceptable (AQ review B1). A native worker reports
/// Success only for a harness exit it proved (exit 0 plus an explicit claim);
/// Unknown, Failed, Expired and Cancelled go to rework, never to completion.
fn outcome_acceptable(outcome: ProcessOutcome) -> bool {
    matches!(outcome, ProcessOutcome::Success)
}
/// The retained default-completion policy, or None (no rows are written).
fn applicable(state: &AppState, r: &results::RecordedResult) -> Option<Delivery> {
    if r.outcome.review != aq_admission::outcome::ReviewRequirement::PolicyActor {
        return None;
    }
    let config = state.config.profiled_execution.as_deref()?;
    let definition = config
        .definition_bodies
        .iter()
        .find(|d| d.artifact() == &r.outcome.validation_policy)?;
    policy::parse(definition.body())
}

/// Runs after a result is durably recorded (new or duplicate POST) and on
/// explicit replay. A confirmed row is final. Verified delivery can resolve
/// rework that was required solely because publication failed.
pub async fn settle_after_record(
    state: &AppState,
    report_id: Uuid,
) -> Result<Option<AutoSettlement>> {
    // Boxed: the settlement future is large, and callers (publication, the
    // sweeps, result recording) await it inline on a bounded stack.
    Box::pin(settle_after_record_at(state, report_id, None)).await
}

async fn settle_after_record_at(
    state: &AppState,
    report_id: Uuid,
    observed: Option<aq_admission::TaskRevision>,
) -> Result<Option<AutoSettlement>> {
    let mut tx = begin(state).await?;
    let r = results::load_locked(state, &mut tx, report_id).await?;
    // An independent delivery decision owns its frozen completion (the sweep
    // drives it here after a restart), with or without a Git grant.
    if independent::recorded(&mut tx, report_id).await?.is_some() {
        tx.rollback().await.map_err(db)?;
        return Box::pin(independent::drive(state, report_id))
            .await
            .map(Some);
    }
    if has_delivery_grant(&mut *tx, r.report.binding.attempt_id).await? {
        return Ok(None);
    }
    lock_settlement(&mut tx, report_id).await.map_err(db)?;
    if let Some(receipt) = reviewed_revision::receipt(&mut tx, report_id).await?
        && managed_review::is_managed(&receipt)
    {
        let review =
            serde_json::from_value(receipt["operation_id"].clone()).map_err(|_| unavailable())?;
        tx.rollback().await.map_err(db)?;
        Box::pin(complete_reviewed_revision(state, report_id, review)).await?;
        let row = sqlx::query("SELECT * FROM profiled_auto_settlements WHERE report_id=$1")
            .bind(report_id)
            .fetch_optional(&state.store.pool)
            .await
            .map_err(db)?;
        return row.as_ref().map(status).transpose();
    }
    let Some(delivery) = applicable(state, &r) else {
        return Ok(None);
    };
    let existing = graph_completion::lock_row(&mut tx, report_id)
        .await
        .map_err(db)?;
    if let Some(row) = &existing
        && checkpoint::key(row).is_some()
    {
        return status(row).map(Some);
    }
    if existing
        .as_ref()
        .is_none_or(|row| row.get::<i32, _>("dispatch_count") == 0)
        && crate::checkpoint_feedback::recovery::blocks_settlement(&mut tx, report_id).await?
    {
        return Ok(None);
    }
    let mut conflict = None;
    let mut publication_rework = None;
    if let Some(row) = &existing {
        let s = status(row)?;
        match s.disposition {
            AutoDisposition::Confirmed | AutoDisposition::EvidenceOnly => {
                tx.commit().await.map_err(db)?;
                return Ok(Some(s));
            }
            // A replay of a final rework also (re)records the B4 replacement
            // facts, which a first evaluation may have found incomplete.
            AutoDisposition::ReworkRequired
                if s.reason.as_deref() == Some("delivery_unpublished")
                    && s.operation_id.is_none() =>
            {
                publication_rework = Some(s);
            }
            AutoDisposition::ReworkRequired => {
                tx.commit().await.map_err(db)?;
                Box::pin(replacement_facts_after_rework(state, report_id)).await;
                return Ok(Some(s));
            }
            AutoDisposition::Prepared => {
                // The Graph service may have been unavailable at preparation.
                // Re-evaluate before sending the frozen CAS for the first time.
                let (verdict, mut evidence) = evaluate_locked(state, &mut tx, &r, delivery).await?;
                if let Verdict::Hold(reason @ ("source_not_retained" | "effects_unknown")) = verdict
                {
                    graph_completion::hold(&mut tx, report_id, now(state)?, reason)
                        .await
                        .map_err(db)?;
                    let held = graph_completion::record_noncompletion(
                        &mut tx,
                        report_id,
                        r.report.binding.attempt_id,
                        (ACTOR, "held", reason),
                        &evidence,
                        now(state)?,
                    )
                    .await
                    .map_err(db)?
                    .ok_or_else(unavailable)?;
                    tx.commit().await.map_err(db)?;
                    return Ok(Some(held));
                }
                let has_landing = !s.evidence["delivery"]["landing"].is_null();
                if verdict != Verdict::Complete
                    || (has_landing && evidence["delivery"]["landing"].is_null())
                    || !crate::task_workspace_delivery::gate(state, &mut tx, &r, true).await?
                {
                    return Err(AppError::Conflict(
                        super::publication::ancestry::LANDING_CHANGED.into(),
                    ));
                }
                if let Some(expected) = s.evidence.get("expected_task") {
                    evidence["expected_task"] = expected.clone();
                }
                let refreshed = sqlx::query(
                    "UPDATE profiled_auto_settlements SET evidence=$2 WHERE report_id=$1 RETURNING *",
                )
                .bind(report_id).bind(evidence).fetch_one(&mut *tx).await.map_err(db)?;
                return dispatch(state, tx, &refreshed, &r).await.map(Some);
            }
            // Once possibly dispatched, only the SAME payload is replayed.
            AutoDisposition::Possible => {
                return dispatch(state, tx, row, &r).await.map(Some);
            }
            AutoDisposition::Held => conflict = s.reason.filter(|reason| terminal_conflict(reason)),
        }
    }
    // H5: a parked (Held / RetainedSuspended) predecessor is suspended, never
    // success or failure; the hold survives until the successor's BootstrapAck.
    let suspended =
        crate::hibernation::suspended_hold(&mut tx, r.report.binding.attempt_id).await?;
    let (verdict, evidence) = match suspended {
        Some((reason, evidence)) => (Verdict::Hold(reason), evidence),
        None => evaluate_locked(state, &mut tx, &r, delivery).await?,
    };
    let verdict = if matches!(verdict, Verdict::Complete)
        && !crate::task_workspace_delivery::gate(state, &mut tx, &r, true).await?
    {
        Verdict::Hold("workspace_delivery_pending")
    } else {
        verdict
    };
    if let Some(s) = publication_rework
        && (verdict != Verdict::Complete || evidence["delivery"]["landing"].is_null())
    {
        tx.commit().await.map_err(db)?;
        Box::pin(replacement_facts_after_rework(state, report_id)).await;
        return Ok(Some(s));
    }
    if verdict == Verdict::Complete && evidence_only::designated(state, &r) {
        let settlement = evidence_only::record(state, &mut tx, &r, "default_policy").await?;
        tx.commit().await.map_err(db)?;
        return Ok(Some(settlement));
    }
    let time = now(state)?;
    let (disposition, reason) = match verdict {
        Verdict::Rework(reason) => ("rework_required", reason),
        // A version conflict re-evaluates but never re-dispatches the stale
        // expected version; only a new report can be settled again.
        Verdict::Hold(_) | Verdict::Complete if conflict.is_some() => {
            ("held", conflict.as_deref().ok_or_else(unavailable)?)
        }
        Verdict::Hold(reason) => ("held", reason),
        Verdict::Complete => {
            let Some(observed) = observed else {
                let original = rebase::retained_context(&mut tx, &r).await;
                tx.rollback().await.map_err(db)?;
                let task = rebase::expected_revision(state, &r.spec.task, original.as_ref(), false)
                    .await
                    .unwrap_or_else(|| r.spec.task.clone());
                return Box::pin(settle_after_record_at(state, report_id, Some(task))).await;
            };
            let task = rebase::expected_for(&r, &observed).clone();
            let mut evidence = evidence;
            if task != r.spec.task {
                evidence["expected_task"] = json!(task);
            }
            let row =
                prepare_locked(state, &mut tx, &r, &task, evidence, time, "Default policy").await?;
            return dispatch(state, tx, &row, &r).await.map(Some);
        }
    };
    let s = graph_completion::record_noncompletion(
        &mut tx,
        report_id,
        r.report.binding.attempt_id,
        (ACTOR, disposition, reason),
        &evidence,
        time,
    )
    .await
    .map_err(db)?
    .ok_or(crate::error::AppError::Internal)?;
    tx.commit().await.map_err(db)?;
    if s.disposition == AutoDisposition::ReworkRequired {
        Box::pin(replacement_facts_after_rework(state, report_id)).await;
    }
    Ok(Some(s))
}

/// Best effort after the rework row is durable: a failure here never changes
/// or fails the settlement; the replay and the sweep record the facts later.
async fn replacement_facts_after_rework(state: &AppState, report_id: Uuid) {
    match record_replacement_facts(state, report_id).await {
        Ok(facts) if facts.changed => {
            tracing::info!(%report_id, source_retained = facts.source_retained, effects_quiescent = facts.effects_quiescent, "replacement facts recorded for reworked attempt");
        }
        Ok(_) => {}
        Err(error) => {
            tracing::warn!(%report_id, ?error, "replacement facts deferred");
        }
    }
}

async fn locked_identity(
    state: &AppState,
    tx: &mut Transaction<'_, Postgres>,
    result: &results::RecordedResult,
) -> std::result::Result<authority::AuthorityView, authority::AuthorityError> {
    let session = &result.report.binding.session;
    authority::load_locked(state, tx, session, Policy::IdentityOnly).await
}

/// Prove retained source and quiescent effects before replacement can release
/// the claim, including after a launch failure or a delivery hold.
pub async fn record_replacement_facts(
    state: &AppState,
    report_id: Uuid,
) -> Result<ReplacementFacts> {
    let (facts, _) = Box::pin(replacement_facts(state, report_id, false, None)).await?;
    Ok(facts)
}

/// Task b5e1c7a3: once a verified delivery completed the task (the result's
/// settlement is confirmed), record the stopped attempt's retained source and
/// its effects' quiescence, so `attempt.show` does not keep reporting them
/// pending and unknown. Facts only: nothing is released, decided or retried
/// here, and an unfinished effect ledger leaves the effects unknown.
pub(crate) async fn record_delivered_facts(
    state: &AppState,
    report_id: Uuid,
) -> Result<ReplacementFacts> {
    let mut tx = begin(state).await?;
    let r = results::load_locked(state, &mut tx, report_id).await?;
    lock_settlement(&mut tx, report_id).await.map_err(db)?;
    locked_identity(state, &mut tx, &r).await?;
    let confirmed = delivered(&mut tx, report_id).await?;
    let attempt = r.report.binding.attempt_id;
    let hot = lock_hot_state(&mut tx, attempt).await.map_err(db)?;
    let facts = if confirmed && r.is_current_report_head && hot.stop.known_stopped() {
        let mut facts = refresh_stopped_facts_locked(state, &mut tx, &r).await?;
        if !facts.source_retained
            && let Some(merge) = deliverable::merged_locked(&mut tx, &r).await?
        {
            let mut hot = lock_hot_state(&mut tx, attempt).await.map_err(db)?;
            hot.retention = Retention::Retained {
                receipt: reference(format!("aq.delivery-merge/{report_id}"), &merge)?,
            };
            facts = save_facts(&mut tx, &r, &hot, true).await?;
        }
        facts
    } else {
        current_facts(&hot, false)
    };
    tx.commit().await.map_err(db)?;
    Ok(facts)
}

pub(crate) async fn delivered_without_facts(
    state: &AppState,
    after: Option<Uuid>,
    limit: i64,
) -> Result<Vec<Uuid>> {
    sqlx::query_scalar(
        "SELECT s.report_id FROM profiled_auto_settlements s
         JOIN profiled_result_heads h USING(attempt_id,report_id)
         JOIN profiled_authority_hot a USING(attempt_id)
         WHERE s.disposition='confirmed' AND a.state#>>'{stop,kind}'='stopped'
           AND (a.state#>>'{retention,kind}' IS DISTINCT FROM 'retained'
             OR a.state#>>'{effects,kind}' IS DISTINCT FROM 'quiescent')
           AND ($1::uuid IS NULL OR s.report_id>$1)
         ORDER BY s.report_id LIMIT $2",
    )
    .bind(after)
    .bind(limit)
    .fetch_all(&state.store.pool)
    .await
    .map_err(db)
}

/// aq-git, when this server has source retention configured.
fn git(state: &AppState) -> Option<SocketGit> {
    let retention = state.source_retention.as_ref()?;
    Some(SocketGit::new(&retention.config.git_socket))
}

pub(crate) async fn refresh_stopped_facts_locked(
    state: &AppState,
    tx: &mut Transaction<'_, Postgres>,
    r: &results::RecordedResult,
) -> Result<ReplacementFacts> {
    let attempt = r.report.binding.attempt_id;
    let mut hot = lock_hot_state(tx, attempt).await.map_err(db)?;
    let mut changed =
        retain_replacement_source_locked(tx, git(state).as_ref(), r, &mut hot, false).await?;
    // An unreadable effect ledger leaves the effects unknown without undoing
    // the retained source: its reads run under their own savepoint.
    if !matches!(hot.effects, Effects::Quiescent { .. }) {
        let mut ledger = sqlx::Connection::begin(&mut **tx).await.map_err(db)?;
        match settle_replacement_effects_locked(&mut ledger, r, &mut hot).await {
            Ok(quiescent) => {
                ledger.commit().await.map_err(db)?;
                changed |= quiescent;
            }
            Err(error) => {
                ledger.rollback().await.map_err(db)?;
                tracing::debug!(report_id = %r.report.report_id, %attempt, ?error, "stopped attempt effects stay unknown");
            }
        }
    }
    save_facts(tx, r, &hot, changed).await
}

fn current_facts(hot: &HotState, changed: bool) -> ReplacementFacts {
    ReplacementFacts {
        source_retained: matches!(hot.retention, Retention::Retained { .. }),
        effects_quiescent: matches!(hot.effects, Effects::Quiescent { .. }),
        changed,
    }
}

async fn save_facts(
    tx: &mut PgConnection,
    r: &results::RecordedResult,
    hot: &HotState,
    changed: bool,
) -> Result<ReplacementFacts> {
    if changed {
        hot.validate_against(&r.report.binding)
            .map_err(|_| AppError::Internal)?;
        save_hot_state(tx, r.report.binding.attempt_id, hot)
            .await
            .map_err(db)?;
    }
    Ok(current_facts(hot, changed))
}

/// Reconcile the current delivery hold supported by its recorded worker and PR outcomes.
/// Resolve the current report from the task so an earlier result cannot authorize a retry.
pub async fn recover_held_for_retry(state: &AppState, task: Uuid) -> Result<()> {
    recover_held_for_retry_exact(state, task, None, None)
        .await
        .map(drop)
}
/// Owner retry also reconciles confirmed pushed source after cancellation and
/// failed checkpoints without a delivery decision. The code names missing proof.
pub(crate) async fn recover_held_for_retry_exact(
    state: &AppState,
    task: Uuid,
    predecessor: Option<Uuid>,
    owner_operation: Option<Uuid>,
) -> Result<Option<&'static str>> {
    let pool = &state.store.pool;
    let report = match held_report(pool, task).await.map_err(db)? {
        Some(report) => Some(report),
        None => cancelled_retry_report(pool, task).await.map_err(db)?,
    };
    let report = match (report, predecessor, owner_operation) {
        (None, Some(attempt), Some(_)) => sqlx::query_scalar(
            "SELECT h.report_id FROM profiled_result_heads h JOIN execution_attempts a USING(attempt_id)
             WHERE h.attempt_id=$1 AND a.task_id=$2 AND a.holds_task",
        )
        .bind(attempt)
        .bind(task)
        .fetch_optional(pool)
        .await
        .map_err(db)?,
        _ => report,
    };
    let report = match report {
        Some(_) => report,
        None => sqlx::query_scalar(
            "SELECT h.report_id FROM profiled_result_heads h JOIN execution_attempts a USING(attempt_id)
             JOIN profiled_auto_settlements s ON s.report_id=h.report_id
             WHERE a.task_id=$1 AND a.holds_task AND s.disposition='held' AND s.reason='graph_version_conflict'",
        )
        .bind(task)
        .fetch_optional(pool)
        .await
        .map_err(db)?,
    };
    if let Some(report) = report
        && is_retry_report(pool, report, predecessor)
            .await
            .map_err(db)?
    {
        let (_, gap) = Box::pin(replacement_facts(state, report, true, owner_operation)).await?;
        return Ok(gap.map(Gap::code));
    }
    Ok(None)
}

async fn replacement_facts(
    state: &AppState,
    report_id: Uuid,
    owner_retry: bool,
    owner_operation: Option<Uuid>,
) -> Result<(ReplacementFacts, Option<Gap>)> {
    let shown = failed_checkpoint::shown_head(state, report_id, owner_operation).await?;
    let mut tx = begin(state).await?;
    let r = results::load_locked(state, &mut tx, report_id).await?;
    lock_settlement(&mut tx, report_id).await.map_err(db)?;
    let view = locked_identity(state, &mut tx, &r).await?;
    let task = r.spec.task.task_id;
    let attempt = r.report.binding.attempt_id;
    // A cancelled head may have no publication. Recheck the pushed report or the
    // owner's exact failed attempt under lock before reconciling its ledgers.
    let cancelled_retry = owner_retry
        && view.cancellation_id.is_some()
        && (cancelled_retry_report(&mut *tx, task).await.map_err(db)? == Some(report_id)
            || (view.stopped && cancelled_retry::authorized(&mut tx, &r, owner_operation).await?));
    let settlement = graph_completion::lock_row(&mut tx, report_id)
        .await
        .map_err(db)?
        .as_ref()
        .map(status)
        .transpose()?;
    let launch_failed = r.launch_failed
        && !view.revoked
        && view.cancellation_id.is_none()
        && settlement
            .as_ref()
            .is_none_or(|s| s.disposition == AutoDisposition::Held && s.operation_id.is_none())
        && crate::hibernation::suspended_hold(&mut tx, attempt)
            .await?
            .is_none();
    let reworked = match settlement {
        Some(ref s) => {
            s.disposition == AutoDisposition::ReworkRequired
                || (s.disposition == AutoDisposition::Held
                    && s.reason.as_deref() == Some(VERSION_CONFLICT))
        }
        None if owner_retry || (!view.revoked && view.cancellation_id.is_none()) => {
            cancelled_retry || held_report(&mut *tx, task).await.map_err(db)? == Some(report_id)
        }
        None => false,
    };
    // Only a retry without an existing settlement can introduce new rework evidence.
    let operation = owner_operation.filter(|_| !reworked && !launch_failed && settlement.is_none());
    let publication_retry = match operation {
        Some(op) => publication_retry::evidence(&mut tx, &r, op).await?,
        None => None,
    };
    // A failed checkpoint requires a confirmed task ref head before recording any facts.
    let checkpoint_retry = match operation {
        Some(op) if publication_retry.is_none() && !view.revoked => {
            failed_checkpoint::evidence(&mut tx, &r, op, shown).await?
        }
        _ => None,
    };
    let settled_by_owner = owner_settled(&mut tx, attempt).await.map_err(db)?;
    let mut hot = lock_hot_state(&mut tx, attempt).await.map_err(db)?;
    let (checkpoint_retry, gap) = match checkpoint_retry {
        Some(Ok(evidence)) => (Some(evidence), None),
        Some(Err(gap)) => (None, Some(gap)),
        None => (None, None),
    };
    let cancelled_report = view.cancellation_id.is_some() && view.stopped;
    if !(reworked
        || launch_failed
        || cancelled_report
        || publication_retry.is_some()
        || checkpoint_retry.is_some())
        || !r.is_current_report_head
        || !view.holds_task
        || !view.stopped
        || (owner_retry && (view.revoked || view.cancellation_id.is_some()) && !cancelled_retry)
        || !hot.stop.known_stopped()
        || settled_by_owner
    {
        let facts = current_facts(&hot, false);
        tx.commit().await.map_err(db)?;
        return Ok((facts, gap));
    }
    let mut changed =
        retain_replacement_source_locked(&mut tx, git(state).as_ref(), &r, &mut hot, owner_retry)
            .await?;
    changed |= settle_replacement_effects_locked(&mut tx, &r, &mut hot).await?;
    let facts = save_facts(&mut tx, &r, &hot, changed).await?;
    // Only a checkpoint retry reports which replacement proof is still missing.
    let gap = match checkpoint_retry {
        Some(_) if !facts.source_retained => Some(Gap::SourceMissing),
        Some(_) if !facts.effects_quiescent => Some(Gap::EffectsOutstanding),
        _ => gap,
    };
    if facts.source_retained && facts.effects_quiescent {
        // These proofs are mutually exclusive. A launch failure never reaches
        // delivery: this settlement alone lets its task be offered again.
        let retry = if launch_failed {
            use aq_machine_control::launch_failure::{PROVIDER_LIMITED, REASON};
            let reason = match r.report.provider_limit {
                Some(_) => PROVIDER_LIMITED,
                None => REASON,
            };
            let evidence =
                json!({"policy_actor":ACTOR,"decided_by":reason,"report":r.receipt_artifact});
            Some((reason, evidence))
        } else if let Some(evidence) = publication_retry {
            Some((publication_retry::REASON, evidence))
        } else {
            checkpoint_retry.map(|e| (failed_checkpoint::REASON, e))
        };
        if let Some((reason, evidence)) = retry {
            let time = now(state)?;
            let decision = (ACTOR, "rework_required", reason);
            let recorded = graph_completion::record_noncompletion(
                &mut tx, report_id, attempt, decision, &evidence, time,
            )
            .await
            .map_err(db)?;
            if !launch_failed {
                recorded.ok_or(AppError::Internal)?;
            }
        }
    }
    tx.commit().await.map_err(db)?;
    Ok((facts, gap))
}

async fn retain_replacement_source_locked(
    tx: &mut Transaction<'_, Postgres>,
    git: Option<&SocketGit>,
    r: &results::RecordedResult,
    hot: &mut HotState,
    retry: bool,
) -> Result<bool> {
    let attempt = r.report.binding.attempt_id;
    let report_id = r.report.report_id;
    if matches!(hot.retention, Retention::Retained { .. }) {
        return Ok(false);
    }
    let enrolled = has_delivery_grant(&mut **tx, attempt).await?;
    if enrolled
        && let Some(pushed) = aq_delivery::git_grant::pushed_of(&mut **tx, report_id)
            .await
            .map_err(db)?
    {
        let reference = reference(format!("aq.git-task-ref/{report_id}"), &json!(pushed))?;
        hot.retention = Retention::Retained { receipt: reference };
        return Ok(true);
    }
    let pushed_receipt = if enrolled {
        sqlx::query_scalar::<_, Option<Uuid>>(
            "SELECT source_receipt_id FROM delivery_pushed_results WHERE report_id=$1",
        )
        .bind(report_id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(db)?
        .flatten()
    } else {
        None
    };
    let confirmed = match pushed_receipt {
        Some(op) => Some(crate::source_retention::load_confirmed_locked(tx, op, r).await?),
        None => crate::source_retention::first_confirmed_locked(tx, r)
            .await?
            .map(|(_, source)| source),
    };
    if let Some(confirmed) = confirmed {
        hot.retention = Retention::Retained {
            receipt: reference(
                format!("aq.git-import-receipt/{}", confirmed.receipt.receipt_id),
                &confirmed.acknowledgement,
            )?,
        };
        return Ok(true);
    }
    // A launch failure without a turn changed nothing: its own input export is its
    // source, as for a launch that never started. A provider limit after a turn
    // never takes this path: its work is the pushed head or receipt above.
    if r.launch_failed && r.report.agent_turns == Some(0) {
        use crate::profiled_execution::closure::settlement::source_receipt_locked;
        if let Ok(receipt) = source_receipt_locked(tx, attempt).await {
            hot.retention = Retention::Retained { receipt };
            return Ok(true);
        }
    }
    match git {
        Some(git) if enrolled && matches!(hot.stop, Stop::Stopped { .. }) => {
            branch_custody(tx, git, r, hot, retry).await
        }
        _ => Ok(false),
    }
}

/// P54: a stopped Git-granted attempt's source custody is its task branch in
/// aq-git. Moved from the grant's lease: retained at that head. A result that
/// changed nothing ([`changed_nothing`]): nothing to keep, recorded as the
/// branch where the lease left it. Otherwise the push is owed: the task is
/// held [`holds::SOURCE_PUSH_OWED`] until a later read sees the branch move.
/// An aq-git read error changes nothing; the next pass reads again.
async fn branch_custody(
    tx: &mut Transaction<'_, Postgres>,
    git: &SocketGit,
    r: &results::RecordedResult,
    hot: &mut HotState,
    retry: bool,
) -> Result<bool> {
    let (attempt, report_id) = (r.report.binding.attempt_id, r.report.report_id);
    let Some(row) = sqlx::query(
        "SELECT g.repository_id,g.task_ref,g.lease,
                (l.execution_spec#>>'{source,repository_binding_generation}')::bigint AS generation
         FROM delivery_git_grants g JOIN profiled_launches l USING(attempt_id) WHERE g.attempt_id=$1",
    )
    .bind(attempt)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)?
    else {
        return Ok(false);
    };
    let (task_ref, lease): (String, Option<String>) = (row.get("task_ref"), row.get("lease"));
    let Some(generation) = row
        .get::<Option<i64>, _>("generation")
        .and_then(|g| u64::try_from(g).ok())
    else {
        return Ok(false);
    };
    let repository_id = row.get("repository_id");
    let target = GitTarget {
        repository_id,
        binding_generation: aq_delivery::binding_refs::current(
            &mut **tx,
            repository_id,
            generation,
        )
        .await
        .map_err(db)?,
    };
    let head = match git.show_ref(&target, &task_ref).await {
        Ok(head) => head,
        Err(error) => {
            tracing::debug!(%report_id, %attempt, ?error, "task branch unread; custody read again next pass");
            return Ok(false);
        }
    };
    let (project, task, now) = (
        r.spec.lifecycle.project_id,
        r.spec.task.task_id,
        chrono::Utc::now(),
    );
    let fact = if head != lease {
        holds::push_arrived(tx, (project, task), now)
            .await
            .map_err(hold_error)?;
        json!({"ref": task_ref, "head": head})
    } else if changed_nothing(&r.report) {
        json!({"ref": task_ref, "head": head, "changed": false})
    } else if hot.cancellation_id.is_some()
        || crate::profiled_execution::disposition::source_unavailable::node_interrupted(&r.report)
    {
        // An interrupted run's uncommitted work is lost: the source-unavailable
        // deadline ends it, so no push is owed.
        return Ok(false);
    } else if delivered(tx, report_id).await? {
        // A delivered result's custody comes from its merge, not a later push.
        return Ok(false);
    } else if retry {
        // A retry gives up the owed push and re-runs from the last pushed head.
        holds::push_given_up(tx, (project, task), now)
            .await
            .map_err(hold_error)?;
        json!({"ref": task_ref, "head": head, "owed_push_given_up": true})
    } else {
        if holds::push_owed(tx, (project, task, attempt), now)
            .await
            .map_err(hold_error)?
        {
            tracing::info!(%report_id, %attempt, %task, "result reported changes its task branch does not show; push owed");
        }
        return Ok(false);
    };
    hot.retention = Retention::Retained {
        receipt: reference(format!("aq.git-task-ref/{report_id}"), &fact)?,
    };
    Ok(true)
}

async fn delivered(tx: &mut Transaction<'_, Postgres>, report_id: Uuid) -> Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM profiled_auto_settlements WHERE report_id=$1 AND disposition='confirmed')",
    )
    .bind(report_id)
    .fetch_one(&mut **tx)
    .await
    .map_err(db)
}

fn hold_error(error: aq_machine_control::Error) -> AppError {
    match error {
        aq_machine_control::Error::Db(e) => db(e),
        _ => AppError::Internal,
    }
}
async fn settle_replacement_effects_locked(
    tx: &mut Transaction<'_, Postgres>,
    r: &results::RecordedResult,
    hot: &mut HotState,
) -> Result<bool> {
    let report_id = r.report.report_id;
    if matches!(hot.effects, Effects::Quiescent { .. }) {
        return Ok(false);
    }
    let ledger = super::effects::inspect_current_aq_effects_locked(tx, r).await?;
    // Quiescence (every operation final), not the read-only acceptance verdict: a
    // messaging or write profile's finished, returned attempt is replaceable too.
    if !ledger.quiescent() {
        return Ok(false);
    }
    let mut fact = json!({"report": r.receipt_artifact, "stopped": r.receipt.stopped_receipt, "ledger": ledger.digest(), "operations": ledger.operation_count(), "policy_actor": ACTOR});
    if ledger.disposition() != super::effects::LedgerDisposition::Settled {
        fact["ledger_disposition"] = json!(ledger.disposition().name());
    }
    let id = format!("aq.replacement-effects/{report_id}");
    hot.effects = Effects::Quiescent {
        receipt: reference(id, &fact)?,
    };
    Ok(true)
}

/// Reworked attempts that still hold their task without both replacement
/// facts, in report order after `after`. Bounded; the cursor is disposable.
pub async fn reworked_without_facts(
    state: &AppState,
    after: Option<Uuid>,
    limit: i64,
) -> Result<Vec<Uuid>> {
    aq_profiled_state::result_reads::reworked_without_facts(&state.store.pool, after, limit)
        .await
        .map_err(db)
}

/// Judges the server-owned facts ([`facts::gather_locked`]) under the
/// report/attempt locks with the default policy's gate.
async fn evaluate_locked(
    state: &AppState,
    tx: &mut Transaction<'_, Postgres>,
    r: &results::RecordedResult,
    delivery: Delivery,
) -> Result<(Verdict, Value)> {
    let g = facts::gather_locked(state, tx, r, false).await?;
    let v = &g.view;
    let acceptance = result_acceptance(r, v);
    let (source, lineage_unknown) = (&g.source, g.lineage_unknown);
    let unchanged = matches!(source, Some((_, _, false)));
    let conclusion = r.report.conclusion.as_str();
    let claimed = aq_profiled_state::claim::claims_changes(conclusion);
    let failed = matches!(r.report.outcome, ProcessOutcome::Failed);
    let attributable = r.is_current_report_head && v.cancellation_id.is_none() && !v.revoked;
    let agent_blocked = failed && attributable && aq_profiled_state::claim::blocked(conclusion);
    let mut verdict = policy::evaluate(&policy::Gate {
        acceptance,
        source_retained: source.is_some(),
        claimed_changes_missing: unchanged && claimed,
        agent_blocked,
        lineage_unknown,
        checks: &g.checks,
        delivery,
        delivery_state: g.delivery_state,
    });
    let mut evidence = json!({
        "policy_actor": ACTOR,
        "policy": r.outcome.validation_policy,
        "report": r.receipt_artifact,
        "accepted": g.accepted(r),
        "source": g.source_evidence(),
        "checks": g.check_evidence,
        "delivery": {"policy": delivery, "state": g.delivery_state},
    });
    if let Some(landing) = g.landing {
        evidence["delivery"]["landing"] = landing;
    }
    if verdict == Verdict::Complete
        && !refresh_stopped_facts_locked(state, tx, r)
            .await?
            .effects_quiescent
    {
        verdict = Verdict::Hold("effects_unknown");
    }
    Ok((verdict, evidence))
}

fn result_acceptance(
    r: &results::RecordedResult,
    v: &crate::execution::authority::AuthorityView,
) -> Acceptance {
    if !r.is_current_report_head
        || !outcome_acceptable(r.report.outcome)
        || v.revoked
        || v.cancellation_id.is_some()
        || !v.holds_task
    {
        Acceptance::Refused
    } else if !v.stopped {
        Acceptance::NotStopped
    } else {
        Acceptance::Accepted
    }
}

/// Prepares the completion of `r`'s task at `task`: the attempt's pinned
/// revision, or a later one of the same task with the same content.
async fn prepare_locked(
    state: &AppState,
    tx: &mut Transaction<'_, Postgres>,
    r: &results::RecordedResult,
    task: &aq_admission::TaskRevision,
    evidence: Value,
    time: i64,
    accepted_by: &str,
) -> Result<sqlx::postgres::PgRow> {
    // An earlier completion guard may have held a frozen Graph intent. Once
    // the evidence is ready again, resume that same CAS and receipt lookup.
    if let Some(row) = sqlx::query(
        "UPDATE profiled_auto_settlements SET
         disposition=CASE WHEN dispatch_count=0 THEN 'prepared' ELSE 'possible' END,
         reason=NULL,evidence=$2,updated_at_ms=$3
         WHERE report_id=$1 AND disposition='held' AND operation_id IS NOT NULL RETURNING *",
    )
    .bind(r.report.report_id)
    .bind(&evidence)
    .bind(time)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)?
    {
        return Ok(row);
    }
    let rt = state.agent_access.as_deref().ok_or_else(unavailable)?;
    let graph = graph_identity(rt, task.workspace_id)?;
    let op = Uuid::new_v4();
    let reason = match evidence["reviewed_revision"].as_str() {
        None if evidence["no_change"] == true => format!(
            "Accepted no-change workspace result {} fulfills the task",
            r.report.report_id
        ),
        None if evidence["independent_delivery"].is_string() => format!(
            "Independently verified delivery {} fulfills the task held by result {}",
            evidence["independent_delivery"]
                .as_str()
                .unwrap_or_default(),
            r.report.report_id
        ),
        Some(review) if evidence["review_kind"] == "fast_forward_overlap" => format!(
            "Reviewed fast-forward overlap {review} fulfills the task of result {}",
            r.report.report_id
        ),
        Some(review) => format!(
            "Reviewed correction {review} fulfills the task of result {}",
            r.report.report_id
        ),
        None => format!(
            "{accepted_by} accepted retained result {}",
            r.report.report_id
        ),
    };
    let payload = bytes(
        &json!({"idempotency_key":format!("aq-auto-settlement-v1:{op}"),"reason":reason,"operations":[{"op":"update_node","id":task.task_id,"expected_version":task.version,"patch":{"task_state":"completed"}}]}),
    )?;
    if payload.len() > 8192 {
        return Err(unavailable());
    }
    sqlx::query("INSERT INTO profiled_auto_settlements(report_id,attempt_id,policy_actor,disposition,reason,evidence,operation_id,workspace_id,task_id,expected_version,expected_content_revision,payload_bytes,created_at_ms,updated_at_ms,graph_service) VALUES($1,$2,$3,'prepared',NULL,$4,$5,$6,$7,$8,$9,$10,$11,$11,$12) ON CONFLICT(report_id) DO UPDATE SET disposition='prepared',reason=NULL,evidence=EXCLUDED.evidence,operation_id=EXCLUDED.operation_id,workspace_id=EXCLUDED.workspace_id,task_id=EXCLUDED.task_id,expected_version=EXCLUDED.expected_version,expected_content_revision=EXCLUDED.expected_content_revision,payload_bytes=EXCLUDED.payload_bytes,updated_at_ms=EXCLUDED.updated_at_ms,graph_service=EXCLUDED.graph_service RETURNING *")
        .bind(r.report.report_id).bind(r.report.binding.attempt_id).bind(ACTOR).bind(evidence).bind(op)
        .bind(task.workspace_id).bind(task.task_id)
        .bind(i64::try_from(task.version).map_err(|_| conflict())?)
        .bind(i64::try_from(task.content_revision).map_err(|_| conflict())?)
        .bind(&payload).bind(time).bind(graph)
        .fetch_one(&mut **tx).await.map_err(db)
}

fn graph_identity(rt: &crate::agent_access::Runtime, workspace: Uuid) -> Result<Value> {
    let identity = crate::agent_access::settlement_service_identity(rt, workspace)?;
    Ok(json!({"origin": identity["origin"], "actor": identity["actor"]}))
}

/// Persist the next check before crossing the network. After any possible
/// write, first read the exact receipt. Only an authorized absence can
/// schedule a repeat of the identical request.
async fn dispatch(
    state: &AppState,
    mut tx: Transaction<'_, Postgres>,
    row: &sqlx::postgres::PgRow,
    result: &results::RecordedResult,
) -> Result<AutoSettlement> {
    let rt = state.agent_access.as_deref().ok_or_else(unavailable)?;
    let time = now(state)?;
    let report_id: Uuid = row.get("report_id");
    let workspace: Uuid = row.get("workspace_id");
    let payload: Vec<u8> = row.get("payload_bytes");
    let first_send = row.get::<i32, _>("dispatch_count") == 0;
    let pinned: Option<Value> = row.get("graph_service");
    let matches_actor = graph_identity(rt, workspace)
        .is_ok_and(|identity| pinned.is_none_or(|pin| pin == identity));
    let (settlement, check) = graph_completion::schedule(&mut tx, row, time, matches_actor)
        .await
        .map_err(db)?;
    tx.commit().await.map_err(db)?;
    let Some(next) = check else {
        return Ok(settlement);
    };
    let payload = payload.as_slice();
    let request = |lookup| async move {
        tokio::time::timeout(
            std::time::Duration::from_secs(3),
            crate::agent_access::settlement_graph_request(rt, workspace, payload.to_vec(), lookup),
        )
        .await
    };
    let mut lookup = !first_send;
    let mut outcome = request(lookup).await;
    if !first_send && matches!(&outcome, Ok(Ok((code, raw))) if code.is_success() && raw.is_null())
    {
        let proof =
            if let Some(operation) = settlement.evidence["workspace_target_acceptance"].as_str() {
                let operation = Uuid::parse_str(operation).map_err(|_| unavailable())?;
                Some(
                    Box::pin(
                        crate::profiled_execution::human_results::verify_workspace_resend(
                            state, result, operation,
                        ),
                    )
                    .await?,
                )
            } else {
                None
            };
        let mut tx = begin(state).await?;
        // Older default-policy intents may have crossed the Graph boundary
        // before the effect check existed. Look for their receipt first.
        // Authoritative absence allows a resend only with current owner facts.
        let evidence: Value = row.get("evidence");
        let decided_by = &evidence["decided_by"];
        let workspace_target = proof.is_some();
        if workspace_target {
            aq_delivery::admission_holds::Task {
                project: result.spec.lifecycle.project_id,
                task: result.spec.task.task_id,
            }
            .lock(&mut tx)
            .await
            .map_err(db)?;
        }
        if let Some(key) = checkpoint::key(row) {
            let r = results::load_locked(state, &mut tx, report_id).await?;
            let current = graph_completion::lock_row(&mut tx, report_id)
                .await
                .map_err(db)?
                .ok_or_else(unavailable)?;
            if current.get::<String, _>("disposition") != "possible"
                || current.get::<Option<i64>, _>("next_graph_check_at_ms") != Some(next)
            {
                return status(&current);
            }
            let Some(checked) = checkpoint::evidence(state, &mut tx, &r, key).await? else {
                return status(&current);
            };
            sqlx::query("UPDATE profiled_auto_settlements SET evidence=jsonb_set(evidence,'{checkpoint}',$2)
                         WHERE report_id=$1")
                .bind(report_id).bind(checked).execute(&mut *tx).await.map_err(db)?;
        } else if workspace_target || decided_by != "playbook" {
            let r = results::load_locked(state, &mut tx, report_id).await?;
            let current = graph_completion::lock_row(&mut tx, report_id)
                .await
                .map_err(db)?
                .ok_or_else(unavailable)?;
            if current.get::<String, _>("disposition") != "possible"
                || current.get::<Option<i64>, _>("next_graph_check_at_ms") != Some(next)
            {
                return status(&current);
            }
            let reason = if let Some((id, frozen)) = proof {
                frozen.recheck(&mut tx, &id, &r).await?;
                reviewed_overlap_owner_gates(&mut tx, &r).await?;
                let view = locked_identity(state, &mut tx, &r).await?;
                if !r.is_current_report_head
                    || !view.holds_task
                    || !view.stopped
                    || view.revoked
                    || view.cancellation_id.is_some()
                    || !aq_playbook_domain::delivery_decisions::merge_holds_allow(
                        &mut tx,
                        r.spec.task.task_id,
                        report_id,
                    )
                    .await
                    .map_err(|_| unavailable())?
                    || !crate::task_workspace_delivery::gate(state, &mut tx, &r, false).await?
                {
                    return status(&current);
                }
                deliverable::refusal(state, &mut tx, &r, false)
                    .await?
                    .map(|why| why.as_str())
            } else if decided_by == independent::DECIDED_BY {
                independent::send_fences(state, &mut tx, &r).await?;
                None
            } else if crate::source_retention::first_confirmed_locked(&mut tx, &r)
                .await?
                .is_none()
            {
                Some("source_not_retained")
            } else if !refresh_stopped_facts_locked(state, &mut tx, &r)
                .await?
                .effects_quiescent
            {
                Some("effects_unknown")
            } else {
                None
            };
            if let Some(reason) = reason {
                graph_completion::hold(&mut tx, report_id, now(state)?, reason)
                    .await
                    .map_err(db)?;
                let current = graph_completion::lock_row(&mut tx, report_id)
                    .await
                    .map_err(db)?
                    .ok_or_else(unavailable)?;
                tx.commit().await.map_err(db)?;
                return status(&current);
            }
        }
        let permitted = graph_completion::authorize_resend(&mut tx, report_id, next)
            .await
            .map_err(db)?;
        tx.commit().await.map_err(db)?;
        if permitted {
            lookup = false;
            outcome = request(lookup).await;
        }
    }
    let mut tx = begin(state).await?;
    // The result admission path also takes these locks before the settlement row.
    locked_identity(state, &mut tx, result).await?;
    let current = graph_completion::lock_row(&mut tx, report_id)
        .await
        .map_err(db)?
        .ok_or(crate::error::AppError::Internal)?;
    if current.get::<String, _>("disposition") != "possible"
        || current.get::<Option<i64>, _>("next_graph_check_at_ms") != Some(next)
    {
        let s = status(&current)?;
        tx.commit().await.map_err(db)?;
        return Ok(s);
    }
    let time = now(state)?;
    match outcome {
        Ok(Ok((http, raw))) if http.is_success() => {
            confirm_dispatch_locked(&mut tx, report_id, &current, &raw, time).await?;
        }
        Ok(Ok((http, _))) if http == axum::http::StatusCode::CONFLICT => {
            let reason = if lookup {
                RECEIPT_CONFLICT
            } else {
                VERSION_CONFLICT
            };
            graph_completion::hold(&mut tx, report_id, time, reason)
                .await
                .map_err(db)?;
        }
        Ok(Ok((http, _))) if matches!(http.as_u16(), 401 | 403) => {
            sqlx::query("UPDATE profiled_auto_settlements SET reason=$2 WHERE report_id=$1")
                .bind(report_id)
                .bind(GRAPH_PERMISSION)
                .execute(&mut *tx)
                .await
                .map_err(db)?;
        }
        // Lost or invalid response: stays possible for identical replay.
        _ => {}
    }
    let row = graph_completion::lock_row(&mut tx, report_id)
        .await
        .map_err(db)?
        .ok_or(crate::error::AppError::Internal)?;
    let s = status(&row)?;
    tx.commit().await.map_err(db)?;
    if s.disposition == AutoDisposition::Held && s.reason.as_deref() == Some(VERSION_CONFLICT) {
        Box::pin(replacement_facts_after_rework(state, report_id)).await;
    }
    Ok(s)
}

async fn confirm_dispatch_locked(
    tx: &mut Transaction<'_, Postgres>,
    report_id: Uuid,
    current: &sqlx::postgres::PgRow,
    raw: &Value,
    time: i64,
) -> Result<()> {
    if let Ok(receipt) = completion::confirmed(raw, current) {
        let receipt =
            serde_json::to_value(receipt).map_err(|_| crate::error::AppError::Internal)?;
        graph_completion::confirm(tx, report_id, current.get("attempt_id"), time, receipt)
            .await
            .map_err(db)?;
        if let Some(key) = checkpoint::key(current) {
            crate::checkpoint_feedback::recovery::confirmed(tx, key).await?;
        }
        // An independent delivery ends the original result's delivery hold in
        // the same transaction as the task's completion and claim release.
        if current.get::<Value, _>("evidence")["independent_delivery"].is_string() {
            independent::confirmed_locked(tx, report_id, time).await?;
        }
        if current.get::<Value, _>("evidence")["workspace_target_acceptance"].is_string() {
            use aq_playbook_domain::delivery_decisions::{Decision, record};
            record(
                tx,
                &Decision {
                    task: current.get("task_id"),
                    result: report_id,
                    decision: "completed",
                    reason: None,
                    detail: None,
                    update_from_main: None,
                },
                time,
            )
            .await
            .map_err(|_| AppError::Internal)?;
        }
    }
    Ok(())
}

/// Epic 0 (spec 0016 section 6.2): the locked prelude of a playbook's
/// decision on `report_id`, as `settle_after_record`'s, with the existing
/// settlement row and whether the fences hold. A playbook decides only on the
/// attempt's current report head, while the attempt still holds the task,
/// after its proven stop, and when it was neither revoked nor cancelled.
async fn playbook_locked<'a>(
    state: &'a AppState,
    report_id: Uuid,
    require_grant: bool,
    allow_verified_merge: bool,
    admission: Option<aq_delivery::admission_holds::Task>,
) -> Result<(
    Transaction<'a, Postgres>,
    results::RecordedResult,
    Option<sqlx::postgres::PgRow>,
    bool,
)> {
    let mut tx = begin(state).await?;
    if let Some(admission) = admission {
        admission.lock(&mut tx).await.map_err(db)?;
    }
    let r = results::load_locked(state, &mut tx, report_id).await?;
    if require_grant
        && !has_delivery_grant(&mut *tx, r.report.binding.attempt_id).await?
        && (!allow_verified_merge
            || aq_playbook_domain::delivery_decisions::verified_merge(
                &mut tx,
                r.spec.task.task_id,
                report_id,
            )
            .await
            .map_err(|_| unavailable())?
            .is_none())
    {
        return Err(conflict());
    }
    lock_settlement(&mut tx, report_id).await.map_err(db)?;
    let existing = graph_completion::lock_row(&mut tx, report_id)
        .await
        .map_err(db)?;
    let v = locked_identity(state, &mut tx, &r).await?;
    let hot = lock_hot_state(&mut tx, r.report.binding.attempt_id)
        .await
        .map_err(db)?;
    let fenced = r.is_current_report_head
        && !r.launch_failed
        && v.holds_task
        && v.stopped
        && hot.stop.known_stopped()
        && !v.revoked
        && v.cancellation_id.is_none();
    Ok((tx, r, existing, fenced))
}

/// Catalog 2.3.0 `work.complete`: completes the task with `report_id` through
/// `prepare_locked` / `dispatch` behind [`playbook_locked`]'s fences; the
/// claim is released only on a validated Graph receipt. Idempotent per
/// report: a confirmed result is `Completed` again, a dispatched one replays
/// the same payload, and a Graph version conflict is never dispatched again.
/// A first completion expects the task's current Graph version when only its
/// scheduling metadata (priority, route, labels) moved since the attempt
/// started ([`rebase`]); a content edit keeps the pinned version.
/// A result that is not deliverable (its process outcome is not success, or
/// it has no source receipt) never completes its task, on any of these paths
/// ([`deliverable`]): it is held with `delivery_result_not_deliverable`.
pub async fn complete_by_playbook(state: &AppState, report_id: Uuid) -> Result<Settled> {
    complete_at(state, report_id, None, None, CompletionBasis::Playbook).await
}

/// The squash receipt supplies delivery evidence for a successful result.
/// Human review and any separate delivery hold still require their owner.
pub(crate) async fn require_squash_eligible(
    tx: &mut sqlx::PgConnection,
    r: &results::RecordedResult,
) -> Result<()> {
    use aq_admission::outcome::ReviewRequirement;
    use aq_delivery::retained_publication::PUBLICATION_HOLD;
    use aq_playbook_domain::delivery_decisions::NOT_DELIVERABLE;
    let refused = |reason| {
        crate::error::AppError::Conflict(format!("verified squash settlement refused: {reason}"))
    };
    if !outcome_acceptable(r.report.outcome) || r.launch_failed {
        return Err(refused(
            aq_playbook_domain::delivery_decisions::NOT_DELIVERABLE,
        ));
    }
    if r.outcome.review == ReviewRequirement::HumanOwner {
        return Err(refused("owner_review_required"));
    }
    let decision: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT decision,reason FROM delivery_decisions WHERE result_id=$1")
            .bind(r.report.report_id)
            .fetch_optional(tx)
            .await
            .map_err(db)?;
    match decision
        .as_ref()
        .map(|(state, reason)| (state.as_str(), reason.as_deref()))
    {
        None | Some(("held", Some(PUBLICATION_HOLD | NOT_DELIVERABLE))) => Ok(()),
        _ => Err(refused("delivery_decision_requires_owner")),
    }
}

/// Complete from independently accepted delivery evidence with the normal
/// playbook locks, Graph compare-and-set, receipt and claim release.
pub(crate) async fn complete_reviewed_revision(
    state: &AppState,
    report_id: Uuid,
    review: Uuid,
) -> Result<Settled> {
    complete_at(
        state,
        report_id,
        None,
        None,
        CompletionBasis::Review(review),
    )
    .await
}

#[derive(Clone, Copy)]
pub(super) enum CompletionBasis<'a> {
    Playbook,
    Review(Uuid),
    Squash,
    WorkspaceTarget {
        identity: &'a aq_delivery::retained_publication::Identity,
        frozen: &'a crate::profiled_execution::human_results::WorkspaceBasis,
        actor: &'a super::actor::ActorPin,
    },
}

pub(crate) async fn complete_workspace_target(
    state: &AppState,
    identity: &aq_delivery::retained_publication::Identity,
    frozen: &crate::profiled_execution::human_results::WorkspaceBasis,
    actor: &super::actor::ActorPin,
) -> Result<Settled> {
    complete_at(
        state,
        identity.report_id,
        None,
        None,
        CompletionBasis::WorkspaceTarget {
            identity,
            frozen,
            actor,
        },
    )
    .await
}

pub(super) async fn complete_at(
    state: &AppState,
    report_id: Uuid,
    observed: Option<aq_admission::TaskRevision>,
    recovery: Option<&super::actor::ActorPin>,
    basis: CompletionBasis<'_>,
) -> Result<Settled> {
    let settled = |s: &AutoSettlement| match s.disposition {
        AutoDisposition::Confirmed => Settled::Completed,
        AutoDisposition::EvidenceOnly => Settled::EvidenceOnly,
        AutoDisposition::Prepared | AutoDisposition::Possible => Settled::Pending,
        AutoDisposition::Held | AutoDisposition::ReworkRequired => Settled::Stale,
    };
    let review = match basis {
        CompletionBasis::Review(operation) => Some(operation),
        _ => None,
    };
    let verified_squash = matches!(basis, CompletionBasis::Squash);
    let admission = match basis {
        CompletionBasis::WorkspaceTarget { identity, .. } => {
            Some(aq_delivery::admission_holds::Task {
                project: identity.project_id,
                task: identity.task_id,
            })
        }
        _ => None,
    };
    let (mut tx, r, existing, fenced) = playbook_locked(
        state,
        report_id,
        review.is_none(),
        admission.is_none(),
        admission,
    )
    .await?;
    // The playbook replays an independent decision's frozen completion; it
    // never holds or prepares another one for the original result.
    if independent::recorded(&mut tx, report_id).await?.is_some() {
        tx.rollback().await.map_err(db)?;
        return Ok(settled(
            &Box::pin(independent::drive(state, report_id)).await?,
        ));
    }
    let fenced = fenced
        && !crate::task_workspace_resume::checkpoint_required(&mut tx, r.report.binding.attempt_id)
            .await?;
    if let Some(row) = &existing
        && checkpoint::key(row).is_some()
    {
        return Ok(settled(&status(row)?));
    }
    if existing
        .as_ref()
        .is_none_or(|row| row.get::<i32, _>("dispatch_count") == 0)
        && crate::checkpoint_feedback::recovery::blocks_settlement(&mut tx, report_id).await?
    {
        return Ok(Settled::Pending);
    }
    let prior = existing.as_ref().map(status).transpose()?;
    let workspace_receipt_pending = prior.as_ref().is_some_and(|s| {
        s.disposition == AutoDisposition::Possible
            && s.evidence["workspace_target_acceptance"].is_string()
    });
    // An announced replay can reach work.complete before the policy-held
    // alternate merge has been verified for workspace target acceptance.
    if matches!(basis, CompletionBasis::Playbook)
        && prior
            .as_ref()
            .is_none_or(|s| s.disposition != AutoDisposition::Possible)
        && deliverable::guards(prior.as_ref(), fenced)
        && crate::task_workspace_delivery::policy_held_alternate(&mut tx, report_id).await?
        && crate::task_workspace_delivery::has_scope(
            state,
            &mut tx,
            r.report.binding.attempt_id,
            r.spec.lifecycle.project_id,
            r.spec.task.task_id,
        )
        .await?
    {
        return Ok(Settled::Pending);
    }
    if let CompletionBasis::WorkspaceTarget {
        identity,
        frozen,
        actor,
    } = basis
        && let Some(admission) = admission
        && deliverable::guards(prior.as_ref(), fenced)
        && prior
            .as_ref()
            .is_none_or(|s| s.disposition != AutoDisposition::Possible)
    {
        let merge = &frozen.merge;
        reviewed_overlap_owner_gates(&mut tx, &r).await?;
        use aq_delivery::retained_publication as publication;
        publication::lock_publication(&mut tx, report_id)
            .await
            .map_err(db)?;
        let superseded = publication::superseded_first(&mut tx, report_id)
            .await
            .map_err(db)?
            .map(|(operation, _)| operation);
        if let Some(operation) = publication::in_flight_operation(&mut tx, report_id, superseded)
            .await
            .map_err(db)?
        {
            let reason = publication::in_flight_reason(&mut tx, operation)
                .await
                .map_err(db)?;
            return Err(AppError::Conflict(reason));
        }
        let revision = aq_delivery::admission_holds::Revision {
            result_id: Some(report_id),
            pull_request: i64::try_from(merge.pull_request).ok(),
            published_head: Some(merge.result_head.clone()),
        };
        let (blocked, _) = admission.gate(&mut tx, &revision, true).await.map_err(db)?;
        if blocked {
            return Err(AppError::Conflict(
                "delivery admission requires an explicit release".into(),
            ));
        }
        frozen.recheck(&mut tx, identity, &r).await?;
        if crate::task_workspace_delivery::accepted_main_head(
            state,
            &mut tx,
            &r,
            merge,
            &frozen.main.reference,
        )
        .await?
        .is_none()
            || !crate::task_workspace_delivery::gate(state, &mut tx, &r, false).await?
        {
            return Ok(Settled::Pending);
        }
        actor
            .fence_delegation(&mut tx, (state.clock)().timestamp_millis())
            .await?;
    }
    if let Some(actor) = recovery
        && prior
            .as_ref()
            .is_none_or(|s| s.disposition != AutoDisposition::Confirmed)
    {
        super::publication::ancestry::fence_recovery_settlement(state, &mut tx, &r, actor).await?;
    }
    let correction = reviewed_revision::receipt(&mut tx, report_id).await?;
    match (&correction, review) {
        (Some(receipt), Some(op)) if receipt["operation_id"] == json!(op) => {}
        (None, None) => {}
        _ => return Ok(Settled::Stale),
    }
    if correction.is_none()
        && r.outcome.review == aq_admission::outcome::ReviewRequirement::HumanOwner
        && prior
            .as_ref()
            .is_none_or(|s| s.disposition != AutoDisposition::Confirmed)
    {
        return Ok(Settled::Pending);
    }
    if correction.is_none()
        && !workspace_receipt_pending
        && prior
            .as_ref()
            .is_none_or(|s| s.disposition != AutoDisposition::Confirmed)
        && deliverable::merged_locked(&mut tx, &r).await?.is_some()
        && !aq_playbook_domain::delivery_decisions::merge_holds_allow(
            &mut tx,
            r.spec.task.task_id,
            report_id,
        )
        .await
        .map_err(|_| unavailable())?
    {
        return Ok(Settled::Pending);
    }
    let managed = correction.as_ref().is_some_and(managed_review::is_managed);
    if let Some(receipt) = &correction {
        if managed {
            managed_review::receipt_identity(&mut tx, &r, receipt).await?;
            if prior.as_ref().is_some_and(|s| {
                s.operation_id.is_some()
                    && s.evidence["reviewed_revision"] != receipt["operation_id"]
            }) {
                return Err(conflict());
            }
        } else if !has_delivery_grant(&mut *tx, r.report.binding.attempt_id).await? {
            return Err(conflict());
        }
    }
    if verified_squash && deliverable::guards(prior.as_ref(), fenced) {
        require_squash_eligible(&mut tx, &r).await?;
    }
    if !workspace_receipt_pending
        && deliverable::guards(prior.as_ref(), fenced)
        && let Some(cause) = deliverable::refusal(state, &mut tx, &r, correction.is_some()).await?
    {
        return deliverable::hold(state, tx, &r, prior.as_ref(), cause).await;
    }
    match prior {
        Some(s)
            if s.disposition == AutoDisposition::Possible
                || (s.disposition == AutoDisposition::Prepared && fenced) =>
        {
            if s.disposition == AutoDisposition::Prepared
                && let Some(receipt) = &correction
            {
                reviewed_revision::check_basis(state, &mut tx, &r, receipt).await?;
            }
            return Ok(settled(
                &dispatch(state, tx, existing.as_ref().ok_or_else(unavailable)?, &r).await?,
            ));
        }
        Some(s)
            if s.disposition != AutoDisposition::Held
                || s.reason.as_deref().is_some_and(terminal_conflict) =>
        {
            tx.commit().await.map_err(db)?;
            return Ok(settled(&s));
        }
        _ if !fenced => {
            tx.commit().await.map_err(db)?;
            return Ok(Settled::Stale);
        }
        _ => {}
    }
    if admission.is_none()
        && !crate::task_workspace_delivery::gate(state, &mut tx, &r, false).await?
    {
        return Ok(Settled::Pending);
    }
    if let Some(receipt) = &correction {
        reviewed_revision::check_basis(state, &mut tx, &r, receipt).await?;
    }
    if evidence_only::designated(state, &r) {
        evidence_only::record(state, &mut tx, &r, "playbook").await?;
        tx.commit().await.map_err(db)?;
        return Ok(Settled::EvidenceOnly);
    }
    let overlap = correction
        .as_ref()
        .filter(|r| r["basis"]["integration"]["kind"] == "fast_forward_overlap");
    let observed = if let Some(receipt) = overlap {
        Some(serde_json::from_value(receipt["basis"]["task"].clone()).map_err(|_| unavailable())?)
    } else {
        observed
    };
    let Some(observed) = observed else {
        // Read Graph without the locks, then decide again under them.
        let original = rebase::retained_context(&mut tx, &r).await;
        let exact_merge = if review.is_none()
            && recovery.is_none()
            && !verified_squash
            && let Some(merge) = deliverable::merged_locked(&mut tx, &r).await?
            && let Some(head) = deliverable::source_locked(&mut tx, &r).await?
        {
            merge["expected_head_sha"] == head
        } else {
            false
        };
        tx.rollback().await.map_err(db)?;
        let Some(task) =
            rebase::expected_revision(state, &r.spec.task, original.as_ref(), exact_merge).await
        else {
            return Ok(Settled::Pending);
        };
        return Box::pin(complete_at(state, report_id, Some(task), recovery, basis)).await;
    };
    let task = rebase::expected_for(&r, &observed).clone();
    let (decided_by, decision) = if managed {
        ("default_policy", "reviewed_overlap")
    } else {
        ("playbook", "work.complete")
    };
    let mut evidence = json!({"policy_actor": ACTOR, "decided_by": decided_by,
        "decision": decision, "report": r.receipt_artifact});
    if let CompletionBasis::WorkspaceTarget { frozen, .. } = basis {
        evidence["workspace_target_acceptance"] = json!(frozen.merge.operation_id);
    }
    if task != r.spec.task {
        evidence["expected_task"] = json!(task);
    }
    let acceptance = if let Some(operation) = review {
        evidence["reviewed_revision"] = json!(operation);
        if overlap.is_some() {
            evidence["review_kind"] = json!("fast_forward_overlap");
        }
        "Reviewed correction"
    } else {
        "Playbook"
    };
    let row = prepare_locked(state, &mut tx, &r, &task, evidence, now(state)?, acceptance).await?;
    Ok(settled(&dispatch(state, tx, &row, &r).await?))
}

/// Catalog 2.3.0 `work.return`: refuses `report_id` for rework with the
/// playbook's `reason` code behind [`playbook_locked`]'s fences, then records
/// the replacement facts ([`record_replacement_facts`]) so that the
/// replacement owner admits a new attempt. Idempotent per report: a result
/// already refused is `Returned` again (and its facts are recorded again); a
/// completed or completing one is `Stale`.
pub async fn return_by_playbook(
    state: &AppState,
    report_id: Uuid,
    reason: &str,
) -> Result<Settled> {
    for delay_ms in [100, 250, 500] {
        match return_once(state, report_id, reason).await {
            // The contended transaction has rolled back. Reacquire the locks
            // and check the same report and current authority again.
            Err(crate::error::AppError::Busy) => {
                tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
            }
            outcome => return outcome,
        }
    }
    return_once(state, report_id, reason).await
}

async fn return_once(state: &AppState, report_id: Uuid, reason: &str) -> Result<Settled> {
    let (mut tx, r, existing, fenced) =
        playbook_locked(state, report_id, true, false, None).await?;
    if reviewed_revision::receipt(&mut tx, report_id)
        .await?
        .is_some()
        || independent::recorded(&mut tx, report_id).await?.is_some()
    {
        return Ok(Settled::Stale);
    }
    let existing = existing.as_ref().map(status).transpose()?;
    let held = existing
        .as_ref()
        .is_none_or(|s| s.disposition == AutoDisposition::Held);
    let reworked = existing.is_some_and(|s| s.disposition == AutoDisposition::ReworkRequired);
    if !reworked && (!held || !fenced) {
        tx.commit().await.map_err(db)?;
        return Ok(Settled::Stale);
    }
    if fenced {
        use crate::playbooks::host_adapters::{DeliveryOps, ServerDelivery};
        let operations = ServerDelivery::new(state.clone());
        let target = operations
            .target(r.spec.lifecycle.project_id)
            .await
            .map_err(|_| AppError::Busy)?;
        let delivery = if target.is_some() {
            Some(operations.commands().await.ok_or(AppError::Busy)?)
        } else {
            None
        };
        let scope = (r.spec.task.task_id, r.report.binding.attempt_id, report_id);
        let hold = aq_delivery::result_guard::hold_if_protected(
            &mut tx,
            scope,
            delivery.as_ref().zip(target.as_ref()),
            now(state)?,
        )
        .await
        .map_err(|error| match error {
            aq_delivery::DeliveryError::Database(error) => db(error),
            _ => AppError::Busy,
        })?;
        if hold.is_some() {
            tx.commit().await.map_err(db)?;
            return Ok(Settled::Stale);
        }
    }
    if !reworked {
        let held_as: Option<String> = sqlx::query_scalar(
            "SELECT reason FROM delivery_decisions WHERE result_id=$1 AND decision='held'",
        )
        .bind(report_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?
        .flatten();
        // A permanent publication refusal needs an operator redispatch, and a
        // moved PR head waits for its head.
        if held_as.as_deref() == Some(aq_delivery::retained_publication::HOST_REFUSAL_HOLD)
            || held_as.as_deref() == Some(aq_delivery::commands::PR_HEAD_HOLD)
        {
            return Ok(Settled::Stale);
        }
        // Read current eligibility only after the historical result and custody
        // fences. An obsolete harness is final rework, never a pending error.
        let manifest: Option<sqlx::types::Json<aq_session_protocol::LaunchManifest>> = sqlx::query_scalar(
            "SELECT l.launch_manifest FROM profiled_launches l JOIN profiled_v2_proposals p USING(attempt_id) WHERE l.attempt_id=$1 AND p.proposal#>>'{policy,schema_version}'='3'",
        ).bind(r.report.binding.attempt_id).fetch_optional(&mut *tx).await.map_err(db)?;
        let refusal = manifest
            .as_ref()
            .and_then(|m| aq_admission::long_return_refusal(&m.0));
        let settlement_reason = refusal.as_ref().map_or(reason, |r| r.code);
        let mut evidence = json!({"policy_actor": ACTOR, "decided_by": "playbook", "decision": "work.return", "reason": settlement_reason, "report": r.receipt_artifact});
        if let Some(refusal) = refusal {
            evidence["requested_reason"] = json!(reason);
            evidence["return_fallback"] = json!(refusal);
            evidence["detail"] = json!(refusal.detail());
        }
        sqlx::query("INSERT INTO profiled_auto_settlements(report_id,attempt_id,policy_actor,disposition,reason,evidence,created_at_ms,updated_at_ms) VALUES($1,$2,$3,'rework_required',$4,$5,$6,$6) ON CONFLICT(report_id) DO UPDATE SET disposition=EXCLUDED.disposition,reason=EXCLUDED.reason,evidence=EXCLUDED.evidence,updated_at_ms=EXCLUDED.updated_at_ms")
            .bind(report_id).bind(r.report.binding.attempt_id).bind(ACTOR).bind(settlement_reason).bind(evidence).bind(now(state)?)
            .execute(&mut *tx).await.map_err(db)?;
    }
    tx.commit().await.map_err(db)?;
    // Before the replacement facts, so that the next attempt's startup reads them.
    let thread = aq_task_comments::Thread {
        project_id: r.spec.lifecycle.project_id,
        task_id: r.spec.task.task_id,
    };
    post_failed_checks(state, report_id, thread).await;
    Box::pin(replacement_facts_after_rework(state, report_id)).await;
    Ok(Settled::Returned)
}

/// The system comments naming what the result's failed required checks
/// showed, and the conflict a retry's merge of current main into its retained
/// commit ran into (task d5ee42e1: the target head and the conflicting paths),
/// each once per result. Best effort: they never fail the return.
async fn post_failed_checks(state: &AppState, report_id: Uuid, thread: aq_task_comments::Thread) {
    let pool = &state.store.pool;
    let max = aq_task_comments::MAX_BODY_BYTES;
    // A bounded read (bridge timeouts), so that a slow database cannot hold the return.
    let bodies = async {
        use aq_playbook_domain::delivery_store as store;
        let mut tx = aq_playbook_domain::bridge_tx(pool).await?;
        let checks = store::failed_checks_comment(&mut tx, report_id, max).await?;
        let conflict = store::stale_checks_conflict_comment(&mut tx, report_id).await?;
        Ok::<_, aq_playbook_domain::Error>([
            ("aq.checks-failed", checks),
            ("aq.stale-checks-conflict", conflict),
        ])
    };
    let bodies = match bodies.await {
        Ok(bodies) => bodies,
        Err(error) => {
            tracing::warn!(%report_id, ?error, "failed checks comment not read");
            return;
        }
    };
    let author = aq_task_comments::Author::System {
        component: "aq.swarm".into(),
    };
    for (kind, body) in bodies {
        let Some(body) = body else { continue };
        let id = Uuid::new_v5(&thread.task_id, format!("{kind}/{report_id}").as_bytes());
        match aq_task_comments::add(pool, id, thread, &author, &body, (state.clock)()).await {
            Ok(_) | Err(aq_task_comments::Error::IdConflict) => {}
            Err(error) => tracing::warn!(%report_id, ?error, kind, "delivery comment not posted"),
        }
    }
}

#[cfg(test)]
mod outcome_tests {
    use aq_admission::transport::ProcessOutcome;
    #[test]
    fn only_a_success_outcome_is_acceptable() {
        assert!(super::outcome_acceptable(ProcessOutcome::Success));
        for refused in [
            ProcessOutcome::Unknown,
            ProcessOutcome::Failed,
            ProcessOutcome::Expired,
            ProcessOutcome::Cancelled,
        ] {
            assert!(!super::outcome_acceptable(refused));
        }
    }
}
