//! Durable supervisor follow-through for a stopped or exhausted attempt.
use crate::{
    AppState,
    agent_access::supervisor_conversation,
    error::AppError,
    profiled_execution::{replacement, settlement},
};
use aq_machine_control::{failed_checkpoint::Gap, holds};
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Value, json};
use sqlx::{PgPool, Row};
use uuid::Uuid;

const CHECK_MS: i64 = 60_000;
const UNCHANGED_CHECK_MS: i64 = 300_000;
#[cfg(feature = "test-support")]
const FORMAT: u32 = 264;

pub(crate) fn available(_state: &AppState) -> bool {
    #[cfg(feature = "test-support")]
    return _state.store.fixture_profile.is_none_or(|v| v >= FORMAT);
    #[cfg(not(feature = "test-support"))]
    true
}

#[derive(Clone, Copy)]
struct Action {
    owner: &'static str,
    name: &'static str,
    request: &'static str,
}

fn action(blocker: &str, delivery: bool) -> Option<Action> {
    let (owner, name, request) = match blocker {
        "replacement_effects_unreconciled" | "failed_checkpoint_effects_outstanding"
            if !delivery =>
        {
            (
                "aq_worker",
                "reconcile_worker_effects",
                "Ask the worker to inspect the original retained workspace and reconcile the attempt's outstanding operations against their receipts.",
            )
        }
        "replacement_effects_unreconciled"
        | "failed_checkpoint_effects_outstanding"
        | "replacement_delivery_effects_pending"
        | "failed_checkpoint_delivery_recorded" => (
            "delivery_playbook",
            "reconcile_delivery_effects",
            "Ask delivery to reconcile the original publication and operation receipts for this result.",
        ),
        aq_machine_control::fresh::HOLD => (
            "project_supervisor",
            "review_project_revision",
            "Check the current project binding against the original source and delivery evidence. Reconcile existing work first. A fresh start requires an explicit decision under the new binding. Never reuse old approval.",
        ),
        "source_unavailable" => (
            "project_supervisor",
            "inspect_unavailable_source",
            "Source custody was not established within the reconcile window. Inspect the stopped result and resolve its protected effects or owner gates before explicitly abandoning the old lineage; do not reuse unproven partial work.",
        ),
        "replacement_prior_execution_uncertain" => (
            "aq_worker",
            "verify_stop",
            "Ask the worker to verify the original execution and recover its stop receipt.",
        ),
        "replacement_source_retention_unknown" => (
            "aq_worker",
            "verify_retained_source",
            "Ask the worker to locate the original retained workspace and verify its source receipt.",
        ),
        "replacement_lineage_history_unknown" => (
            "aq_operator",
            "recover_attempt_history",
            "Recover the unavailable original attempt history.",
        ),
        "owner_retry_evidence_wait_expired" => (
            "project_supervisor",
            "inspect_retry_evidence",
            "Inspect the stopped result, retained workspace and operation receipts to identify the missing proof.",
        ),
        // Task 0890c907-cb15-4970-91bc-20261210e734: the wait is the result's publication.
        "replacement_publication_redispatch_pending" | "replacement_publication_unreachable" => (
            "project_supervisor",
            "inspect_publication",
            "Inspect the result's publication with result.publication.show. When its target is reachable, result.publication.redispatch queues it again; an owner retry of this attempt starts a new one instead.",
        ),
        code if holds::is_budget_hold(code) => (
            "project_supervisor",
            "inspect_retry_exhaustion",
            "Review the exhausted retry budget and the latest evidence for this attempt. If a further retry is warranted, obtain an explicit retry decision for this failure.",
        ),
        code => {
            let gap = Gap::from_code(code)?;
            let (owner, name, request) = gap.explain();
            (owner, name, request)
        }
    };
    Some(Action {
        owner,
        name,
        request,
    })
}

/// Called after the ordinary offer path has blocked an attempt. An active
/// attempt waiting for its normal result does not enter evidence recovery.
pub(crate) async fn track(
    pool: &PgPool,
    (project, revision): (Uuid, u64),
    tasks: &[Uuid],
    blocker: &str,
    now_ms: i64,
) -> Result<(), AppError> {
    let Some(action) = action(blocker, false) else {
        return Ok(());
    };
    sqlx::query(include_str!("recovery_track.sql"))
        .bind(project)
        .bind(tasks)
        .bind(i64::try_from(revision).map_err(|_| AppError::Internal)?)
        .bind(blocker)
        .bind(action.owner)
        .bind(action.name)
        .bind(now_ms)
        .bind(holds::is_budget_hold(blocker))
        .execute(pool)
        .await
        .map_err(crate::error::db)?;
    Ok(())
}

/// Import the existing expired-retry handoff, including notices from before
/// the recovery schedule was introduced. The rejected retry stays terminal.
async fn import_expired(pool: &PgPool, now_ms: i64) -> Result<(), AppError> {
    let db = crate::error::db;
    let mut tx = pool.begin().await.map_err(db)?;
    let row = sqlx::query(include_str!("recovery_notice.sql"))
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
    let Some(row) = row else { return Ok(()) };
    let blocker: String = row.get("blocker");
    let assigned = action(&blocker, false)
        .or_else(|| action("owner_retry_evidence_wait_expired", false))
        .ok_or(AppError::Internal)?;
    sqlx::query(
        "INSERT INTO task_attempt_recovery
            (project_id,project_revision,task_id,attempt_id,retry_operation_id,blocker,owner,action,next_check_at_ms)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9)
         ON CONFLICT (attempt_id,project_revision) DO UPDATE
         SET retry_operation_id=excluded.retry_operation_id, next_check_at_ms=excluded.next_check_at_ms",
    )
    .bind(row.get::<Uuid, _>("project_id"))
    .bind(row.get::<i64, _>("project_revision"))
    .bind(row.get::<Uuid, _>("task_id"))
    .bind(row.get::<Uuid, _>("predecessor"))
    .bind(row.get::<Uuid, _>("operation_id"))
    .bind(blocker)
    .bind(assigned.owner)
    .bind(assigned.name)
    .bind(now_ms)
    .execute(&mut *tx)
    .await
    .map_err(db)?;
    tx.commit().await.map_err(db)
}

struct Check {
    attempt: Uuid,
    revision: i64,
    project: Uuid,
    task: Uuid,
    retry: Option<Uuid>,
    blocker: String,
    action: String,
    evidence: Option<Value>,
    claimed_until: i64,
}

async fn claim(pool: &PgPool, now_ms: i64) -> Result<Option<Check>, AppError> {
    let row = sqlx::query(
        "WITH due AS (
            SELECT attempt_id,project_revision FROM task_attempt_recovery
            WHERE next_check_at_ms <= $1 ORDER BY next_check_at_ms,attempt_id,project_revision
            LIMIT 1 FOR UPDATE SKIP LOCKED
         )
         UPDATE task_attempt_recovery r SET next_check_at_ms=$2 FROM due
         WHERE (r.attempt_id,r.project_revision)=(due.attempt_id,due.project_revision)
         RETURNING r.*",
    )
    .bind(now_ms)
    .bind(now_ms + CHECK_MS)
    .fetch_optional(pool)
    .await
    .map_err(crate::error::db)?;
    Ok(row.map(|r| Check {
        attempt: r.get("attempt_id"),
        revision: r.get("project_revision"),
        project: r.get("project_id"),
        task: r.get("task_id"),
        retry: r.get("retry_operation_id"),
        blocker: r.get("blocker"),
        action: r.get("action"),
        evidence: r.get("evidence_checked"),
        claimed_until: r.get("next_check_at_ms"),
    }))
}

async fn inspect(pool: &PgPool, check: &Check) -> Result<sqlx::postgres::PgRow, AppError> {
    sqlx::query(include_str!("recovery_inspect.sql"))
        .bind(check.attempt)
        .bind(check.revision)
        .fetch_one(pool)
        .await
        .map_err(crate::error::db)
}

pub(crate) async fn deliver(state: &AppState) -> Result<(), AppError> {
    if !available(state) {
        return Ok(());
    }
    let pool = &state.store.pool;
    let now_ms = (state.clock)().timestamp_millis();
    import_expired(pool, now_ms).await?;
    sqlx::query(include_str!("recovery_revision.sql"))
        .bind(now_ms)
        .execute(pool)
        .await
        .map_err(crate::error::db)?;
    let Some(check) = claim(pool, now_ms).await? else {
        return Ok(());
    };
    let before = inspect(pool, &check).await?;
    let current = before.get::<bool, _>("binding_current")
        && (before.get::<bool, _>("holds_task") || before.get::<bool, _>("current_hold"));
    if current && let Some(report) = before.get::<Option<Uuid>, _>("report_id") {
        // Use the existing stopped-result owner. Its own locks recheck the
        // current report, retained source and complete effect ledger.
        if let Err(error) = settlement::record_replacement_facts(state, report).await {
            tracing::debug!(%report, ?error, "stopped result evidence check deferred");
        }
    }
    let row = inspect(pool, &check).await?;
    let still_current = current
        && row.get::<bool, _>("binding_current")
        && (row.get::<bool, _>("holds_task") || row.get::<bool, _>("current_hold"));
    let report = row.get::<Option<Uuid>, _>("report_id");
    let blocker = if still_current {
        let assessment = replacement::assess_task_for_revision(
            state,
            check.task,
            now_ms as u64,
            check.revision as u64,
        )
        .await?;
        let mut blocker = assessment
            .blocked()
            .filter(|code| action(code, false).is_some())
            .or_else(|| {
                row.get::<bool, _>("current_hold")
                    .then_some(check.blocker.as_str())
            });
        // An expired failed-checkpoint retry may have a more precise, current
        // source or delivery blocker than the generic B4 replacement decision.
        if check.retry.is_some()
            && matches!(
                blocker,
                Some("replacement_effects_unreconciled" | "replacement_source_retention_unknown")
            )
            && let Some(report) = report
            && let Some(Err(gap)) = aq_machine_control::failed_checkpoint::recorded(
                &mut *pool.acquire().await.map_err(crate::error::db)?,
                check.task,
                check.attempt,
                report,
            )
            .await
            .map_err(crate::error::db)?
        {
            blocker = Some(gap.code());
        }
        blocker
    } else {
        None
    };
    let source_expired = still_current
        && row.get::<bool, _>("source_interrupted")
        && report.is_some()
        && row.get::<Option<String>, _>("stop_receipt").is_some()
        && row.get::<Option<String>, _>("source_receipt").is_none()
        && row
            .get::<Option<i64>, _>("report_recorded_at_ms")
            .is_some_and(|at| {
                now_ms.saturating_sub(at)
                    >= crate::profiled_execution::disposition::SOURCE_RECONCILE_MS
            });
    let revision = row.get::<Option<String>, _>("report_revision");
    let evidence = json!({
        "report_id": report, "report_revision": revision,
        "source_disposition": source_expired.then_some("source_unavailable"),
        "authority_revision": row.get::<Option<i64>, _>("authority_revision"),
        "stop_receipt": row.get::<Option<String>, _>("stop_receipt"),
        "source_receipt": row.get::<Option<String>, _>("source_receipt"),
        "effects_receipt": row.get::<Option<String>, _>("effects_receipt"),
        "delivery_pending": row.get::<bool, _>("delivery_pending"),
    });
    let plan = blocker.and_then(|code| {
        let owner_action = if source_expired {
            "source_unavailable"
        } else {
            code
        };
        action(owner_action, row.get("delivery_pending")).map(|a| (code, a))
    });
    finish(state, &check, plan, evidence, now_ms).await
}

async fn finish(
    state: &AppState,
    check: &Check,
    plan: Option<(&str, Action)>,
    evidence: Value,
    now_ms: i64,
) -> Result<(), AppError> {
    let db = crate::error::db;
    let changed = plan.is_some_and(|(blocker, action)| {
        check.blocker != blocker
            || check.action != action.name
            || check.evidence.as_ref() != Some(&evidence)
    });
    let next = plan.map(|_| {
        now_ms
            + if changed {
                CHECK_MS
            } else {
                UNCHANGED_CHECK_MS
            }
    });
    let mut tx = state.store.pool.begin().await.map_err(db)?;
    let saved = sqlx::query(
        "UPDATE task_attempt_recovery SET
           blocker=COALESCE($4,blocker), owner=COALESCE($5,owner), action=COALESCE($6,action),
           evidence_checked=$7, last_checked_at_ms=$8, next_check_at_ms=$9
         WHERE attempt_id=$1 AND project_revision=$2 AND next_check_at_ms=$3",
    )
    .bind(check.attempt)
    .bind(check.revision)
    .bind(check.claimed_until)
    .bind(plan.map(|(code, _)| code))
    .bind(plan.map(|(_, a)| a.owner))
    .bind(plan.map(|(_, a)| a.name))
    .bind(&evidence)
    .bind(now_ms)
    .bind(next)
    .execute(&mut *tx)
    .await
    .map_err(db)?;
    if saved.rows_affected() == 1
        && let Some((blocker, action)) = plan
    {
        let original_unnotified = match check.retry {
            Some(operation) => !sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT FROM mailbox_operations WHERE operation_id=$1
                  AND response->>'contract'='internal-work-supervisor-notice-1')",
            )
            .bind(operation)
            .fetch_one(&mut *tx)
            .await
            .map_err(db)?,
            None => false,
        };
        if original_unnotified || changed {
            // Serialize the notice with claim release and project rebinding.
            let live: Option<bool> = sqlx::query_scalar(
                "SELECT a.holds_task OR EXISTS(
                    SELECT FROM task_holds_current t WHERE t.attempt_id=a.attempt_id AND t.reason=$4
                 ) FROM execution_attempts a CROSS JOIN project_execution_bindings b
                 WHERE a.attempt_id=$1 AND b.project_id=$2 AND b.revision=$3
                   AND (SELECT report_id FROM profiled_result_heads WHERE attempt_id=$1)
                       IS NOT DISTINCT FROM ($5::jsonb->>'report_id')::uuid
                   AND (SELECT record_revision FROM profiled_authority_hot WHERE attempt_id=$1)
                       IS NOT DISTINCT FROM ($5::jsonb->>'authority_revision')::bigint
                 FOR SHARE OF a,b",
            )
            .bind(check.attempt)
            .bind(check.project)
            .bind(check.revision)
            .bind(blocker)
            .bind(&evidence)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db)?;
            if live != Some(true) {
                return Ok(());
            }
            let operation = check
                .retry
                .filter(|_| original_unnotified)
                .unwrap_or_else(Uuid::new_v4);
            let retry = check.retry.map_or_else(String::new, |id| {
                format!("Owner retry {id} reached its evidence deadline. ")
            });
            let body = format!(
                "Recover held task {} in project {}. Attempt {}. {retry}Blocker {}. Owner {}. {} \
                 Evidence checked at {} ms: {}. Next check at {} ms. \
                 Use the existing exact owner answer or result feedback if present. \
                 Keep the current claim until the original evidence permits settlement or replacement.",
                check.task,
                check.project,
                check.attempt,
                blocker,
                action.owner,
                action.request,
                now_ms,
                evidence,
                next.unwrap_or(now_ms),
            );
            supervisor_conversation::system_message_with_operation(
                &mut tx,
                Some(check.project),
                &body,
                now_ms as u64,
                operation,
            )
            .await?;
        }
    }
    tx.commit().await.map_err(db)
}

pub(crate) async fn readiness(
    pool: &PgPool,
    project: Uuid,
    task: Uuid,
    now_ms: i64,
) -> Result<Option<Value>, AppError> {
    let row = sqlx::query(
        "SELECT r.owner, r.action, r.next_check_at_ms, (
            SELECT d.decision_id FROM question_decisions d JOIN question_checkpoints c USING (decision_id)
            JOIN profiled_result_heads h ON (h.attempt_id,h.report_id)=(r.attempt_id,c.report_id)
            WHERE (d.project_id,d.task_id,d.attempt_id)=(r.project_id,r.task_id,r.attempt_id)
              AND d.state='pending' AND d.expires_at_ms>$3
            ORDER BY d.created_at_ms DESC,d.decision_id LIMIT 1
         ) AS decision_id
         FROM task_attempt_recovery r JOIN project_execution_bindings b
            ON (b.project_id,b.revision)=(r.project_id,r.project_revision)
         JOIN execution_attempts a USING (attempt_id)
         WHERE r.project_id=$1 AND r.task_id=$2 AND r.next_check_at_ms IS NOT NULL
            AND (a.holds_task OR EXISTS (
                SELECT FROM task_holds_current t WHERE t.project_id=r.project_id AND t.task_id=r.task_id
                    AND t.attempt_id=r.attempt_id AND t.reason=r.blocker))
         ORDER BY a.holds_task DESC, r.next_check_at_ms, r.attempt_id LIMIT 1",
    ).bind(project).bind(task).bind(now_ms).fetch_optional(pool).await.map_err(crate::error::db)?;
    Ok(row.and_then(|row| {
        let next = DateTime::<Utc>::from_timestamp_millis(row.get("next_check_at_ms"))?;
        let mut recovery = json!({
            "owner": row.get::<String, _>("owner"),
            "action": row.get::<String, _>("action"),
            "next_check_at": next.to_rfc3339_opts(SecondsFormat::Millis, true),
        });
        if let Some(decision) = row.get::<Option<Uuid>, _>("decision_id") {
            recovery["owner_decision"] = json!(decision);
        }
        Some(recovery)
    }))
}

/// A supervised hold can predate an attempt or outlive the worker. Only
/// expose the current task's review schedule, never the cross-project ledger.
pub(crate) async fn review(
    pool: &PgPool,
    project: Uuid,
    task: Uuid,
) -> Result<Option<Value>, AppError> {
    let row: Option<(String, String, i64)> = sqlx::query_as(
        "SELECT CASE WHEN value#>>'{status,kind}'='escalated' THEN 'global_supervisor'
                     ELSE value#>>'{owner,kind}' END,
                value#>>'{cause,state}', (value->>'next_check_ms')::bigint
         FROM supervisor_followthrough, jsonb_each(ledger->'findings')
         WHERE singleton AND value#>>'{cause,mechanism}'='hold_review'
           AND value#>>'{cause,project}'=$1 AND value#>>'{cause,task}'=$2
           AND value#>>'{status,kind}' IN ('recovering','escalated')
         ORDER BY 3 LIMIT 1",
    )
    .bind(project.to_string())
    .bind(task.to_string())
    .fetch_optional(pool)
    .await
    .map_err(crate::error::db)?;
    Ok(row.and_then(|(owner,reason,ms)| {
        let next=DateTime::<Utc>::from_timestamp_millis(ms)?;
        let action=match reason.as_str() {
            "replacement_project_revision_changed"=>"review_project_revision",
            "policy"|"delivery_policy_held"=>"review_delivery_policy",
            "not_mergeable"=>"verify_pull_request_and_checks",
            "stopped_claim"=>"reconcile_stopped_attempt",
            _ if reason.contains("environment")=>"verify_environment_and_worker",
            _=>"review_current_hold",
        };
        Some(json!({"owner":owner,"action":action,"next_check_at":next.to_rfc3339_opts(SecondsFormat::Millis,true)}))
    }))
}
