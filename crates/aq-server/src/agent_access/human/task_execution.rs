//! Explicit retry over the B4 replacement owner.
pub(crate) mod recovery_notice;
mod retained_revision;
mod source_conflict;
use super::graph_actions::{Claim, OwnerRead, current};
use super::*;
use crate::dashboard_api::{
    actions::{self, ActionKind, ActionRequest, Outcome, Registry, existing},
    contract::Scope,
    errors::ApiError,
};
use crate::profiled_execution::replacement;
use aq_human_work::TaskRetry as Retry;
use aq_machine_control::{holds, owner_retry};
use aq_profiled_state::replacement_sql as sql;
use async_trait::async_trait;

pub(crate) struct TaskRetry(Arc<ReadRuntime>);
/// Recorded as the reason of an override whose retry stated none.
const NO_REASON: &str = "owner retry (no reason given)";

pub(crate) fn register(state: &AppState, r: &mut Registry) {
    let runtime = Arc::new(ReadRuntime::new(state));
    r.register(TaskRetry(runtime)).expect("task retry adapter");
}
pub(crate) fn schemas(r: &mut Registry) {
    r.register_schema::<TaskRetry>().expect("task retry schema");
}

fn explicit_reason(request: &ActionRequest) -> bool {
    request.reason.as_deref().is_some_and(|reason| {
        let reason = reason.trim();
        !reason.is_empty() && reason.chars().count() <= holds::REASON_MAX
    })
}

// Publication can refuse an exhausted integration even when no successor
// started. Classify that fresh scheduling state only for the explicit retry.
async fn retry_assessment(
    state: &AppState,
    task: Uuid,
    now: u64,
    revision: u64,
) -> Result<replacement::Assessment> {
    let assessment = replacement::assess_task_for_revision(state, task, now, revision).await?;
    if matches!(assessment, replacement::Assessment::Fresh) {
        let mut conn = state.store.pool.acquire().await.map_err(crate::error::db)?;
        if crate::profiled_execution::local_integration::exhausted(&mut conn, task).await? {
            return Ok(replacement::Assessment::Blocked(
                "retained_integration_attempt_exhausted",
            ));
        }
    }
    Ok(assessment)
}

async fn authorize(
    state: &AppState,
    runtime: &ReadRuntime,
    user: &User,
    request: &ActionRequest,
    p: &Retry,
) -> std::result::Result<Scope, ApiError> {
    OwnerRead {
        state,
        runtime,
        user,
    }
    .admit(
        request,
        Claim {
            operation: p.operation_id,
            project: p.project_id,
            entity: "task",
            expected: &p.expected_version,
            tasks: &[],
        },
    )
    .await?;
    // Admission refuses permanent holds. An admitted retry may wait for evidence.
    if !actions::journal::admitted(&state.store.pool, p.operation_id).await? {
        let task: Uuid = request
            .subject
            .id
            .parse()
            .map_err(|_| ApiError::invalid())?;
        let revision = crate::project_bindings::current(state, p.project_id).await?;
        let assessment = retry_assessment(state, task, now(state)?, revision.revision).await?;
        if assessment.blocked() == Some(replacement::OWNER_QUESTION_PENDING) {
            return Err(ApiError::new(
                axum::http::StatusCode::UNPROCESSABLE_ENTITY,
                replacement::OWNER_QUESTION_PENDING,
                "",
            )
            .with_message("Answer the pending owner question before retrying this task."));
        }
        let held = assessment.blocked().filter(|code| holds::is_hold(code));
        if matches!(
            held,
            Some("stall_quarantined" | "retained_integration_attempt_exhausted")
        ) && !explicit_reason(request)
        {
            return Err(ApiError::new(
                axum::http::StatusCode::UNPROCESSABLE_ENTITY,
                held.unwrap(),
                "",
            )
            .with_message(&holds::retry_refusal(held.unwrap())));
        }
        // Neither the task ref nor its retained checkpoint can resume an exhausted retained
        // integration: a fresh retry is then accepted as an unrecoverable handoff.
        let held = match held {
            Some(code @ "retained_integration_attempt_exhausted") if p.fresh => {
                if retained_revision::unrecoverable(state, p.project_id, task).await? {
                    Some(aq_machine_control::fresh::RETAINED_SOURCE_UNRECOVERABLE)
                } else {
                    Some(code)
                }
            }
            held => held,
        };
        let abandoned = if p.fresh && matches!(assessment, replacement::Assessment::Fresh) {
            let mut conn = state.store.pool.acquire().await.map_err(crate::error::db)?;
            let latest = holds::latest_attempt(&mut conn, task)
                .await
                .map_err(|_| AppError::Internal)?;
            abandoned_attempt(&mut conn, task, latest).await?.is_some()
        } else {
            false
        };
        let fresh = p.fresh && !abandoned && !stale_base(state, p.project_id, task, held).await?;
        if let Some((code, message)) = aq_machine_control::fresh::refusal(fresh, held) {
            let status = axum::http::StatusCode::UNPROCESSABLE_ENTITY;
            return Err(ApiError::new(status, code, "").with_message(&message));
        }
    }
    Ok(Scope::Project {
        project_id: p.project_id,
    })
}

/// What [`rerun_held_delivery`] marked: the held result, the reason delivery held it for,
/// and whether delivery already held it again for that same reason after an earlier owner
/// retry reran it (a loop a supervisor must see).
struct Rerun {
    result: Uuid,
    reason: Option<String>,
    rehold: bool,
}
impl Rerun {
    fn outcome(self) -> Outcome {
        let mut receipts = vec![existing::entity("delivery_rerun", self.result, None)];
        if let Some(reason) = self.reason {
            if self.rehold {
                receipts.push(existing::entity(DELIVERY_RERUN_REHOLD, &reason, None));
            }
            receipts.push(existing::entity("delivery_hold", reason, None));
        }
        Outcome::confirmed(receipts, vec![])
    }
}
/// The receipt of a delivery rerun whose result delivery held again for the same hold code
/// after an earlier `task.retry` reran it; its id is that hold code.
const DELIVERY_RERUN_REHOLD: &str = "delivery_rerun_rehold";

/// Whether the store records when a retry reran a held result (migration
/// 0387, task d5ee42e1): a test store at an older format has no such column.
fn records_retry(_state: &AppState) -> bool {
    #[cfg(feature = "test-support")]
    {
        const RETRY_REFRESH_FORMAT: u32 = 387;
        if _state
            .store
            .fixture_profile
            .is_some_and(|v| v < RETRY_REFRESH_FORMAT)
        {
            return false;
        }
    }
    true
}

/// The result of `task` that delivery holds while its attempt keeps the
/// task, marked to be announced again: its hold digest is cleared, so the
/// next delivery pass sees its facts as moved (within `decision_repeat_ms`).
/// The owner's retry starts the task's repair-return count again. It also
/// records the retry on the hold (`retried_at_ms`): while the result stays
/// held, its check waits merge the protected target's current head into the
/// task branch when the recorded required checks failed on a head that lacks
/// it, and wait for the checks on that new head instead of answering the old
/// failure again (`aq_delivery::commands::Refresh::retried`).
async fn rerun_held_delivery(state: &AppState, task: Uuid, now: u64) -> Result<Option<Rerun>> {
    let mut tx = state.store.pool.begin().await.map_err(crate::error::db)?;
    // Delivery decided again since an earlier retry reran this result (its digest is set
    // again) and holds it for the reason that retry's receipt named.
    let held: Option<(Uuid, Option<String>, bool)> = sqlx::query_as(
        "SELECT d.result_id,d.reason,COALESCE(d.facts_digest,'')<>'' AND EXISTS(
             SELECT 1 FROM dashboard_operations o WHERE o.kind='task.retry'
               AND o.disposition='confirmed'
               AND o.response->'receipt_refs' @> jsonb_build_array(
                 jsonb_build_object('type','delivery_rerun','id',d.result_id::text),
                 jsonb_build_object('type','delivery_hold','id',d.reason)))
         FROM delivery_decisions d JOIN profiled_result_heads h ON h.report_id=d.result_id
         JOIN execution_attempts a ON a.attempt_id=h.attempt_id
         WHERE d.task_id=$1 AND d.decision='held' AND a.task_id=d.task_id AND a.holds_task
         FOR UPDATE OF d",
    )
    .bind(task)
    .fetch_optional(&mut *tx)
    .await
    .map_err(crate::error::db)?;
    let Some((result, reason, rehold)) = held else {
        return Ok(None);
    };
    sqlx::query("UPDATE delivery_decisions SET facts_digest='' WHERE result_id=$1")
        .bind(result)
        .execute(&mut *tx)
        .await
        .map_err(crate::error::db)?;
    if records_retry(state) {
        sqlx::query("UPDATE delivery_decisions SET retried_at_ms=$2 WHERE result_id=$1")
            .bind(result)
            .bind(i64::try_from(now).unwrap_or(i64::MAX).max(1))
            .execute(&mut *tx)
            .await
            .map_err(crate::error::db)?;
    }
    sqlx::query("UPDATE delivery_tasks SET returns=0 WHERE task_id=$1")
        .bind(task)
        .execute(&mut *tx)
        .await
        .map_err(crate::error::db)?;
    tx.commit().await.map_err(crate::error::db)?;
    Ok(Some(Rerun {
        result,
        reason,
        rehold,
    }))
}

/// Whether delivery holds the current result of the attempt that keeps `task`.
async fn held_delivery(state: &AppState, task: Uuid) -> Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM delivery_decisions d
         JOIN profiled_result_heads h ON h.report_id=d.result_id
         JOIN execution_attempts a ON a.attempt_id=h.attempt_id
         WHERE d.task_id=$1 AND d.decision='held' AND a.task_id=d.task_id AND a.holds_task)",
    )
    .bind(task)
    .fetch_one(&state.store.pool)
    .await
    .map_err(crate::error::db)
}

/// The refusal of a retry whose held attempt sits on a node with no fresh slot report and
/// has no verified stop: neither a rerun nor a replacement can end the hold until the node
/// reports again or the stop is proven. A refusal carries no receipt references, so the
/// attempt and its node are logged with it.
const OFFLINE_STOP_NOT_PROVEN: &str = "retry_holder_node_offline_stop_not_proven";
fn offline_stop_not_proven(
    holder: &crate::profiled_execution::stopped_settlement::OfflineHolder,
) -> Outcome {
    tracing::info!(attempt = %holder.attempt, node = %holder.node, report = ?holder.report_state,
        "task.retry refused: the held attempt's node is offline and its stop is not proven");
    Outcome::refused(OFFLINE_STOP_NOT_PROVEN)
}

/// Only source conflicts verified for the retained report bypass delivery.
async fn held_conflict_needs_worker(state: &AppState, task: Uuid) -> Result<bool> {
    let mut conn = state.store.pool.acquire().await.map_err(crate::error::db)?;
    let Some(result) = aq_delivery::git_grant::held_report(&mut *conn, task)
        .await
        .map_err(crate::error::db)?
    else {
        return Ok(false);
    };
    aq_delivery::git_grant::source_conflict(&mut *conn, task, result)
        .await
        .map_err(crate::error::db)
}

/// The source conflict of `task`'s held result that this retry verified: a pull request
/// conflict delivery recorded on its retained head whatever it held the result for
/// ([`Found::Recorded`]), or a migration number the latest synced main already took
/// (`Ok(None)`: none, or none checked). Or the refusal of a retry whose payload asserted a
/// source conflict (`source_conflict`) that the comparison could not verify or disproved; an
/// unverifiable one names each missing piece of evidence as a blocking reference. Only an
/// asserted conflict or an owner reason starts the comparison: a rerunnable hold without
/// either keeps its delivery rerun.
async fn held_source_conflict(
    state: &AppState,
    request: &ActionRequest,
    p: &Retry,
    task: Uuid,
) -> Result<std::result::Result<Option<Found>, Outcome>> {
    if !p.source_conflict && !explicit_reason(request) {
        return Ok(Ok(None));
    }
    Ok(
        match source_conflict::verify(state, p.project_id, task).await? {
            source_conflict::Verified::Recorded(recorded) => Ok(Some(Found::Recorded(recorded))),
            source_conflict::Verified::Conflict(conflict) => Ok(Some(Found::Migration(conflict))),
            source_conflict::Verified::Absent if p.source_conflict => {
                let code = source_conflict::NOT_FOUND;
                tracing::info!(%task, code, why = "no conflict on the latest synced main",
                    "task.retry refused an asserted source conflict");
                Err(Outcome::refused(code))
            }
            source_conflict::Verified::Unverifiable(missing, why) if p.source_conflict => {
                let code = source_conflict::UNVERIFIABLE;
                let named: Vec<&str> = missing.iter().map(|m| m.code()).collect();
                tracing::info!(%task, code, why, missing = ?named,
                    "task.retry refused an asserted source conflict");
                let refs = (named.iter())
                    .map(|id| existing::entity(source_conflict::MISSING_EVIDENCE, id, None))
                    .collect();
                Err(Outcome::refused(code).blocked_by(refs, None))
            }
            _ => Ok(None),
        },
    )
}

/// A source conflict `task.retry` found for the held result.
enum Found {
    /// Delivery recorded a pull request conflict on the retained head.
    Recorded(source_conflict::Recorded),
    /// A migration number the latest synced main already took.
    Migration(source_conflict::Conflict),
}

/// The owner's reason with the verified conflict appended, within the recorded bound.
fn conflict_reason(reason: &str, conflict: &str) -> String {
    let full = format!("{reason} (verified source conflict: {conflict})");
    full.chars().take(holds::REASON_MAX).collect()
}

/// The receipt type naming one verified migration-number conflict of the released result: its
/// id is the migration path on the retained head.
const SOURCE_CONFLICT_RECEIPT: &str = "source_conflict";
/// The receipt naming the migration main already holds under that number.
const SOURCE_CONFLICT_MAIN_RECEIPT: &str = "source_conflict_main";
/// The held result (`held_result`), its retained head (`retained_head`, the commit) and the
/// latest synced main it was compared with (`synced_main`, the commit), then each conflict.
/// Receipt revisions are versions, so commits are ids of their own receipts.
fn conflict_receipts(c: &source_conflict::Conflict) -> Vec<actions::EntityRef> {
    let mut receipts = vec![
        existing::entity("held_result", c.result, None),
        existing::entity("retained_head", &c.head, None),
        existing::entity("synced_main", &c.main, None),
    ];
    for collision in &c.collisions {
        receipts.push(existing::entity(
            SOURCE_CONFLICT_RECEIPT,
            &collision.head_path,
            None,
        ));
        receipts.push(existing::entity(
            SOURCE_CONFLICT_MAIN_RECEIPT,
            &collision.main_path,
            None,
        ));
    }
    receipts
}

/// The receipt id of [`SOURCE_CONFLICT_RECEIPT`] for a pull request conflict delivery recorded.
const RECORDED_PULL_REQUEST_CONFLICT: &str = "pull_request_conflict";
/// The receipt naming the delivery operation that recorded the pull request conflict.
const SOURCE_CONFLICT_OPERATION_RECEIPT: &str = "source_conflict_operation";
/// The held result, its retained head, the recorded pull request conflict and the delivery
/// operation that recorded it (task a0e401db).
fn recorded_receipts(r: &source_conflict::Recorded) -> Vec<actions::EntityRef> {
    vec![
        existing::entity("held_result", r.result, None),
        existing::entity("retained_head", &r.head, None),
        existing::entity(
            SOURCE_CONFLICT_RECEIPT,
            RECORDED_PULL_REQUEST_CONFLICT,
            None,
        ),
        existing::entity(SOURCE_CONFLICT_OPERATION_RECEIPT, r.operation, None),
    ]
}

/// A disposition ends the lineage. The boolean identifies an expired result
/// whose prior retry hold also needs an owner release receipt.
async fn abandoned_attempt(
    conn: &mut sqlx::PgConnection,
    task: Uuid,
    attempt: Option<Uuid>,
) -> Result<Option<bool>> {
    sqlx::query_scalar(
        "SELECT receipt->>'reason'='hold_expired'
           AND EXISTS(SELECT 1 FROM profiled_result_heads WHERE attempt_id=$1)
         FROM profiled_stopped_dispositions WHERE attempt_id=$1 AND task_id=$2",
    )
    .bind(attempt)
    .bind(task)
    .fetch_optional(conn)
    .await
    .map_err(crate::error::db)
}

/// A fresh retry without a hold requiring new source, whose latest attempt's replacement
/// leaves its retained base for the moving ref ([`replacement::fresh_base`]): it is then a plain
/// retry, and that replacement starts on the project's current source.
async fn stale_base(
    state: &AppState,
    project: Uuid,
    task: Uuid,
    held: Option<&str>,
) -> std::result::Result<bool, AppError> {
    if held.is_some_and(aq_machine_control::fresh::supports) {
        return Ok(false);
    }
    let workspace = crate::project_bindings::current(state, project)
        .await?
        .binding
        .graph_workspace_id;
    let rt = super::runtime(state)?;
    let raw = current(rt, workspace, task, "task").await?;
    let revision = aq_admission::TaskRevision {
        workspace_id: workspace,
        task_id: task,
        version: raw["version"].as_u64().ok_or_else(unavailable)?,
        content_revision: raw["content_revision"].as_u64().ok_or_else(unavailable)?,
    };
    let context = rt.scheduling_context_latest(&revision, state);
    let context = context.await.map_err(|_| unavailable())?;
    let mut conn = state.store.pool.acquire().await.map_err(crate::error::db)?;
    let latest = owner_retry::predecessor(&mut conn, task).await;
    match latest.map_err(|_| AppError::Internal)? {
        Some(attempt) => replacement::fresh_base(state, task, attempt, &context.context).await,
        None => Ok(false),
    }
}
fn now(state: &AppState) -> std::result::Result<u64, AppError> {
    u64::try_from((state.clock)().timestamp_millis())
        .ok()
        .filter(|n| *n > 0)
        .ok_or(AppError::Internal)
}
/// Fresh task read and version check, with the current project revision.
async fn fresh(
    state: &AppState,
    runtime: &ReadRuntime,
    user: &User,
    request: &ActionRequest,
    p: &Retry,
) -> Result<std::result::Result<(Uuid, Value, u64, Uuid), Outcome>> {
    let task: Uuid = request.subject.id.parse().map_err(|_| invalid())?;
    let expected = graph_actions::version(&p.expected_version).ok_or_else(invalid)?;
    let a = access(state, runtime, user.clone(), p.project_id).await?;
    let raw = current(
        super::runtime(state)?,
        a.record.binding.graph_workspace_id,
        task,
        "task",
    )
    .await?;
    let live = raw["version"].as_u64().ok_or_else(unavailable)?;
    if live != expected {
        return Ok(Err(Outcome::conflict(
            [("task".to_string(), live.to_string())].into(),
        )));
    }
    let binding = &a.record.binding;
    Ok(Ok((
        task,
        raw,
        a.record.revision,
        binding.graph_workspace_id,
    )))
}
fn rejected() -> Outcome {
    existing::disposition(actions::Disposition::Rejected)
}
/// A fresh retry of a task held because its binding changed or delivery was unpublished: the held attempt is released as for a replacement, and the task's next attempt is a
/// first attempt from the project's current source. Its earlier results stay retained.
async fn fresh_start(
    state: &AppState,
    user: &User,
    request: &ActionRequest,
    p: &Retry,
    (task, revision): (Uuid, u64),
    assessment: replacement::Assessment,
    anchor: Option<&owner_retry::Anchor>,
) -> std::result::Result<Outcome, AppError> {
    use aq_machine_control::fresh;
    let replacement::Assessment::Blocked(code) = assessment else {
        return Ok(Outcome::refused("fresh_retry_not_applicable"));
    };
    if !fresh::supports(code) {
        return Ok(Outcome::refused("fresh_retry_not_applicable"));
    }
    let now = now(state)?;
    let replacement::Assessment::Replace(r) =
        replacement::fresh_predecessor(state, task, now).await?
    else {
        return Ok(rejected());
    };
    if anchor.is_some_and(|a| a.predecessor != Some(r.predecessor)) {
        return Ok(Outcome::conflict(Default::default()));
    }
    let owner_operation = anchor.map(|_| p.operation_id);
    let reason = request.reason.as_deref().map(str::trim);
    let f = fresh::FreshStart {
        operation_id: p.operation_id,
        hold_code: code.into(),
        reason: reason.filter(|r| !r.is_empty()).unwrap_or(NO_REASON).into(),
        actor: user.email.clone(),
        recorded_at_ms: i64::try_from(now).map_err(|_| AppError::Internal)?,
        project_revision: revision,
    };
    let created = replacement::release_counted(state, task, &r, Some(&f), owner_operation).await?;
    fresh::post(
        &state.store.pool,
        aq_task_comments::Thread {
            project_id: p.project_id,
            task_id: task,
        },
        &f,
        (state.clock)(),
    )
    .await;
    let mut conn = state.store.pool.acquire().await.map_err(crate::error::db)?;
    released_by(&mut conn, p.operation_id, r.predecessor, created).await
}

/// The receipt of a fresh retry accepted as an unrecoverable handoff: the exhausted retained
/// integration's task ref and retained checkpoint were both gone. Its id is the attempt whose
/// work could not be resumed.
const UNRECOVERABLE_HANDOFF: &str = "unrecoverable_handoff";

/// A fresh retry of a task held as `retained_integration_attempt_exhausted` whose task ref is
/// absent from central aq-git and whose retained checkpoint cannot recreate it. It is recorded
/// as a fresh start ([`aq_machine_control::fresh::RETAINED_SOURCE_UNRECOVERABLE`]): the
/// task's next attempt is a first attempt from the project's current source, with the same
/// stop, retention and effect checks as any fresh start. A predecessor that still holds the
/// task is released as for a replacement; one already released (or a lineage an abandonment
/// ended) is only recorded. Its results stay retained.
async fn unrecoverable_start(
    state: &AppState,
    user: &User,
    request: &ActionRequest,
    p: &Retry,
    (task, revision): (Uuid, u64),
    anchor: Option<&owner_retry::Anchor>,
) -> Result<Outcome> {
    use aq_machine_control::fresh;
    let now = now(state)?;
    let reason = request.reason.as_deref().map(str::trim);
    let f = fresh::FreshStart {
        operation_id: p.operation_id,
        hold_code: fresh::RETAINED_SOURCE_UNRECOVERABLE.into(),
        reason: reason.filter(|r| !r.is_empty()).unwrap_or(NO_REASON).into(),
        actor: user.email.clone(),
        recorded_at_ms: i64::try_from(now).map_err(|_| AppError::Internal)?,
        project_revision: revision,
    };
    let (predecessor, mut outcome) = match replacement::fresh_predecessor(state, task, now).await? {
        replacement::Assessment::Replace(r) => {
            if anchor.is_some_and(|a| a.predecessor != Some(r.predecessor)) {
                return Ok(Outcome::conflict(Default::default()));
            }
            // The intent marks a release this retry makes; a predecessor that already
            // released its claim leaves only the fresh start, whose receipt this returns.
            let owner_operation = anchor.filter(|_| r.needs_release).map(|_| p.operation_id);
            let created =
                replacement::release_counted(state, task, &r, Some(&f), owner_operation).await?;
            (r.predecessor, released(r.predecessor, created))
        }
        replacement::Assessment::Fresh => {
            let Some(predecessor) = record_unrecoverable(state, task, &f, now, anchor).await?
            else {
                return Ok(Outcome::conflict(Default::default()));
            };
            (predecessor, Outcome::confirmed(vec![], vec![]))
        }
        replacement::Assessment::Blocked(code) => return Ok(Outcome::refused(code)),
    };
    let receipt = existing::entity(UNRECOVERABLE_HANDOFF, predecessor, None);
    outcome.receipt_refs.push(receipt);
    fresh::post(
        &state.store.pool,
        aq_task_comments::Thread {
            project_id: p.project_id,
            task_id: task,
        },
        &f,
        (state.clock)(),
    )
    .await;
    tracing::info!(%task, %predecessor, operation = %p.operation_id,
        "owner fresh retry accepted as an unrecoverable handoff of a retained integration");
    Ok(outcome)
}

/// Records `f` over the task's attempts when no current lineage remains to release (its
/// predecessor already released its claim or an abandonment ended it), under the release
/// lock of the latest attempt. `None` when the task moved since the retry assessed it.
async fn record_unrecoverable(
    state: &AppState,
    task: Uuid,
    f: &aq_machine_control::fresh::FreshStart,
    now: u64,
    anchor: Option<&owner_retry::Anchor>,
) -> Result<Option<Uuid>> {
    let mut tx = state.store.pool.begin().await.map_err(crate::error::db)?;
    let latest = owner_retry::predecessor(&mut tx, task)
        .await
        .map_err(|_| AppError::Internal)?;
    let Some(latest) = latest else {
        return Ok(None);
    };
    if anchor.is_some_and(|a| a.predecessor.is_some_and(|p| p != latest)) {
        return Ok(None);
    }
    sql::lock_release(&mut tx, task, latest)
        .await
        .map_err(crate::error::db)?;
    let still = matches!(
        replacement::assess_task_in(&mut tx, task, now).await?,
        replacement::Assessment::Fresh
    ) && crate::profiled_execution::local_integration::exhausted(&mut tx, task).await?;
    if !still {
        return Ok(None);
    }
    let released = aq_machine_control::fresh::ReleasedAttempt {
        task,
        released: latest,
    };
    aq_machine_control::fresh::record(&mut tx, released, f, (state.clock)())
        .await
        .map_err(|_| AppError::Internal)?;
    tx.commit().await.map_err(crate::error::db)?;
    Ok(Some(latest))
}

/// A retry authorizes release, not creation of an execution attempt. A second
/// operation observing that release must say that it changed nothing.
fn released(predecessor: Uuid, created: bool) -> Outcome {
    Outcome::confirmed(
        vec![existing::entity(
            if created {
                "replacement_release"
            } else {
                "existing_replacement_release"
            },
            predecessor,
            None,
        )],
        vec![],
    )
}

/// [`released`], also naming the never-started handoff predecessor that
/// `operation` settled, if it did, and the predecessor whose retained base was unrecoverable
/// when `operation` started the task fresh for it (task be0615fc).
async fn released_by(
    conn: &mut sqlx::PgConnection,
    operation: Uuid,
    predecessor: Uuid,
    created: bool,
) -> Result<Outcome> {
    use crate::profiled_execution::handoff;
    let mut outcome = released(predecessor, created);
    if handoff::settled_by(conn, predecessor, operation).await? {
        let settlement = existing::entity(handoff::NONSTART_SETTLEMENT, predecessor, None);
        outcome.receipt_refs.push(settlement);
    }
    if unrecoverable_source_started(conn, operation, predecessor).await? {
        let receipt = replacement::UNRECOVERABLE_SOURCE_RECEIPT;
        outcome
            .receipt_refs
            .push(existing::entity(receipt, predecessor, None));
    }
    Ok(outcome)
}

/// Whether `operation` recorded a fresh start of `predecessor`'s task because its retained base
/// was unrecoverable ([`aq_machine_control::fresh::SOURCE_HOLD`]).
async fn unrecoverable_source_started(
    conn: &mut sqlx::PgConnection,
    operation: Uuid,
    predecessor: Uuid,
) -> Result<bool> {
    use aq_machine_control::fresh;
    if !fresh::has_fresh_starts(conn)
        .await
        .map_err(|_| AppError::Internal)?
    {
        return Ok(false);
    }
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM task_fresh_starts
           WHERE operation_id=$1 AND released_attempt_id=$2 AND hold_code=$3)",
    )
    .bind(operation)
    .bind(predecessor)
    .bind(fresh::SOURCE_HOLD)
    .fetch_one(conn)
    .await
    .map_err(crate::error::db)
}

/// The receipt of a retry whose released predecessor's next attempt waits on admission: its
/// id is the wait's reason code (for example `swarm_concurrency_limit_reached`). The
/// scheduler starts that attempt by itself when the wait ends; a further retry adds nothing.
const ADMISSION_WAIT: &str = "admission_wait";

/// `outcome` with the [`ADMISSION_WAIT`] receipt when the scheduler recorded one for `task`,
/// which no attempt holds.
async fn with_admission_wait(
    conn: &mut sqlx::PgConnection,
    task: Uuid,
    now: chrono::DateTime<chrono::Utc>,
    mut outcome: Outcome,
) -> Result<Outcome> {
    let now = now.timestamp_millis();
    let wait = aq_swarm_settings::admission::task_wait(conn, task, now)
        .await
        .map_err(crate::error::db)?;
    if let Some(code) = wait
        .as_ref()
        .and_then(|w| w.view()["code"].as_str().map(str::to_owned))
    {
        outcome
            .receipt_refs
            .push(existing::entity(ADMISSION_WAIT, code, None));
    }
    Ok(outcome)
}

/// Confirm an observation of an existing release in the same transaction as
/// its intent marker. A released intent whose operation is still unresolved
/// can then recover the original creator's receipt after a lost confirmation.
pub(crate) async fn record_retry_release(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    operation: Uuid,
    task: Uuid,
    predecessor: Uuid,
    created: bool,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<bool> {
    // A retained-integration override creates a new bounded release even if
    // the exhausted predecessor already lost its claim. Keep its operation
    // unresolved until the Graph revision receipt is recorded too.
    let retained: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM task_limit_overrides WHERE operation_id=$1 AND hold_code='retained_integration_attempt_exhausted')")
        .bind(operation).fetch_one(&mut **tx).await.map_err(crate::error::db)?;
    let created = created || retained;
    let existing = if created {
        None
    } else {
        Some(lock_retry(tx, operation).await?)
    };
    let newly_marked = owner_retry::released(tx, operation, task, predecessor, now)
        .await
        .map_err(crate::error::db)?;
    if let Some(original) = existing.filter(|_| newly_marked) {
        let outcome = released_by(tx, operation, predecessor, false).await?;
        let outcome = with_admission_wait(tx, task, now, outcome).await?;
        finish_retry(tx, &original, outcome, now).await?;
        return Ok(false);
    }
    Ok(true)
}

async fn lock_retry(conn: &mut sqlx::PgConnection, operation: Uuid) -> Result<actions::Operation> {
    sqlx::query_scalar::<_, sqlx::types::Json<actions::Operation>>(
        "SELECT response FROM dashboard_operations WHERE operation_id=$1 FOR UPDATE",
    )
    .bind(operation)
    .fetch_one(conn)
    .await
    .map(|op| op.0)
    .map_err(crate::error::db)
}

fn override_confirmed(task: Uuid) -> Outcome {
    Outcome::confirmed(vec![], vec![existing::entity("task", task, None)])
}
fn stale_or_overridden(task: Uuid, overridden: bool) -> Outcome {
    if overridden {
        override_confirmed(task)
    } else {
        Outcome::conflict(Default::default())
    }
}

/// Serialize the terminal deadline receipt with release authorization, which
/// takes a shared lock on the operation. Re-read effects after acquiring it:
/// a release committed by another checker must win over an expired wait.
async fn expire_retry(state: &AppState, operation: Uuid, task: Uuid) -> Result<Outcome> {
    let mut tx = state.store.pool.begin().await.map_err(crate::error::db)?;
    let original = lock_retry(&mut tx, operation).await?;
    if !original.disposition.unresolved() {
        return Ok(Outcome::unknown()); // finish replays the existing terminal receipt.
    }
    let (released, predecessor, overridden): (bool, Option<Uuid>, bool) = sqlx::query_as(
        "SELECT i.released_at IS NOT NULL,i.predecessor,EXISTS(
           SELECT 1 FROM task_limit_overrides o WHERE o.operation_id=i.operation_id AND o.task_id=i.task_id)
         FROM owner_task_retry_intents i WHERE i.operation_id=$1",
    )
    .bind(operation)
    .fetch_one(&mut *tx)
    .await
    .map_err(crate::error::db)?;
    let outcome = || {
        if let Some(predecessor) = predecessor.filter(|_| released) {
            self::released(predecessor, true)
        } else if overridden {
            override_confirmed(task)
        } else {
            Outcome::refused("owner_retry_evidence_wait_expired")
        }
    };
    let now = (state.clock)();
    finish_retry(&mut tx, &original, outcome(), now).await?;
    tx.commit().await.map_err(crate::error::db)?;
    Ok(outcome())
}

async fn finish_retry(
    conn: &mut sqlx::PgConnection,
    original: &actions::Operation,
    outcome: Outcome,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<()> {
    let completed = original
        .with_outcome(
            outcome,
            now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            holds::valid_code,
        )
        .ok_or(AppError::Internal)?;
    sqlx::query("UPDATE dashboard_operations SET response=$2,disposition=$2::jsonb->>'disposition',updated_at=GREATEST(updated_at,$3) WHERE operation_id=$1")
        .bind(original.operation_id)
        .bind(json!(completed))
        .bind(now)
        .execute(conn)
        .await
        .map_err(crate::error::db)?;
    Ok(())
}

pub async fn check_retry(state: &AppState, runtime: &ReadRuntime) -> Result<()> {
    let Some(due) = owner_retry::claim_due::<ActionRequest, actions::Operation>(
        &state.store.pool,
        (state.clock)(),
    )
    .await
    .map_err(crate::error::db)?
    else {
        return Ok(());
    };
    // Expiry is a local evidence decision, so it must not depend on the
    // original principal still existing or on Graph being reachable.
    if owner_retry::anchor(&state.store.pool, due.request.operation_id)
        .await
        .map_err(crate::error::db)?
        .is_some_and(|a| a.expired((state.clock)()))
    {
        let task = due.request.subject.id.parse().map_err(|_| invalid())?;
        expire_retry(state, due.request.operation_id, task).await?;
        return Ok(());
    }
    let Some(user) = state.store.find_user(due.principal_id).await? else {
        return Ok(());
    };
    let request = due.request;
    let original = due.response;
    let payload =
        serde_json::from_value(request.payload.clone()).map_err(|_| AppError::Internal)?;
    let outcome = execute(state, runtime, &user, &request, payload).await;
    actions::finish(state, &user, original, outcome)
        .await
        .map_err(existing::legacy_error)?;
    Ok(())
}

#[async_trait]
impl ActionKind for TaskRetry {
    type Payload = Retry;
    const KIND: &'static str = "task.retry";
    const GRANT: &'static str = "task.retry";
    const TARGET: aq_command_registry::TargetRule = aq_command_registry::TargetRule::Subject;
    async fn authorize(
        &self,
        state: &AppState,
        user: &User,
        request: &ActionRequest,
        p: &Retry,
    ) -> std::result::Result<Scope, ApiError> {
        authorize(state, &self.0, user, request, p).await
    }
    async fn authorize_lookup(
        &self,
        state: &AppState,
        user: &User,
        scope: &Scope,
        operation: Option<&actions::Operation>,
    ) -> std::result::Result<(), ApiError> {
        OwnerRead {
            state,
            runtime: &self.0,
            user,
        }
        .lookup(scope, operation, "task")
        .await
    }
    /// A lookup or the uncertain-operation sweep ([`actions::settle`]) never
    /// fails for want of this observation; it then stays unresolved.
    async fn reconcile(
        &self,
        state: &AppState,
        user: &User,
        operation: &actions::Operation,
    ) -> std::result::Result<Option<Outcome>, ApiError> {
        let observed = settle(state, &self.0, user, operation);
        let observed = tokio::time::timeout(std::time::Duration::from_millis(1500), observed);
        Ok(observed.await.ok().and_then(Result::ok).flatten())
    }
    async fn execute(
        &self,
        state: &AppState,
        user: &User,
        request: &ActionRequest,
        p: Retry,
    ) -> Outcome {
        execute(state, &self.0, user, request, p).await
    }
}

/// An uncertain retry whose task moved past the version it expected can no
/// longer apply: its execution compares that version before any effect. It is
/// confirmed when its own receipt shows the release or the limit override it
/// made, and a conflict otherwise. A retry admitted without an intent row
/// keeps no receipt under its operation ID, so it stays uncertain.
async fn settle(
    state: &AppState,
    runtime: &ReadRuntime,
    user: &User,
    op: &actions::Operation,
) -> Result<Option<Outcome>> {
    let (Some(subject), Scope::Project { project_id }) = (op.subject_refs.first(), &op.scope)
    else {
        return Ok(None);
    };
    let expected = subject.revision.as_deref().and_then(graph_actions::version);
    let (Ok(task), Some(expected), "task") = (
        subject.id.parse::<Uuid>(),
        expected,
        subject.entity_type.as_str(),
    ) else {
        return Ok(None);
    };
    let a = access(state, runtime, user.clone(), *project_id).await?;
    let graph = super::runtime(state)?;
    let raw = current(graph, a.record.binding.graph_workspace_id, task, "task").await?;
    let live = raw["version"].as_u64().ok_or_else(unavailable)?;
    if live <= expected {
        return Ok(None);
    }
    // Read after the version: an effect made before the version moved is visible here.
    let receipt: Option<(bool, Option<Uuid>, bool)> = sqlx::query_as(
        "SELECT i.released_at IS NOT NULL,i.predecessor,EXISTS(SELECT 1 FROM task_limit_overrides o
           WHERE o.operation_id=i.operation_id AND o.task_id=i.task_id)
         FROM owner_task_retry_intents i WHERE i.operation_id=$1 AND i.task_id=$2",
    )
    .bind(op.operation_id)
    .bind(task)
    .fetch_optional(&state.store.pool)
    .await
    .map_err(crate::error::db)?;
    let outcome = match receipt {
        None => None,
        Some((true, Some(predecessor), _)) => Some(released(predecessor, true)),
        Some((_, _, true)) => Some(override_confirmed(task)),
        Some(_) => Some(Outcome::conflict(
            [("task".to_string(), live.to_string())].into(),
        )),
    };
    let Some(outcome) = outcome else {
        return Ok(None);
    };
    if !retained_revision::applies(state, op.operation_id).await? {
        return Ok(Some(outcome));
    }
    let request: Value =
        sqlx::query_scalar("SELECT request FROM owner_task_retry_intents WHERE operation_id=$1")
            .bind(op.operation_id)
            .fetch_one(&state.store.pool)
            .await
            .map_err(crate::error::db)?;
    let request: ActionRequest = serde_json::from_value(request).map_err(|_| AppError::Internal)?;
    let p: Retry =
        serde_json::from_value(request.payload.clone()).map_err(|_| AppError::Internal)?;
    Ok(Some(
        retained_revision::record(state, &request, &p, outcome).await?,
    ))
}

/// `task.dependency.add` with `resume_held`: the subject's limit hold is checked before `edge`
/// is added and overridden after it, under the operation's id, so the task is never neither held
/// nor blocked. Its stopped attempt keeps the claim until the poll replaces it.
pub(super) async fn resume_held(
    (state, user, request): (&AppState, &User, &ActionRequest),
    (record, workspace, task, blocker): (&ProjectRecord, Uuid, Uuid, Uuid),
    edge: impl std::future::Future<Output = Result<Outcome>>,
) -> Result<Outcome> {
    let (project, pool) = (record.binding.project_id, &state.store.pool);
    let a = replacement::assess_task_for_revision(state, task, now(state)?, record.revision);
    let held = sql::resumable(pool, (project, task), &a.await?).await;
    let code = match held.map_err(|_| AppError::Internal)? {
        Ok(code) => code,
        Err(code) => return Ok(Outcome::refused(code)),
    };
    let outcome = edge.await?;
    if outcome.disposition != actions::Disposition::Confirmed {
        return Ok(outcome);
    }
    let why = request.reason.as_deref().map(str::trim);
    let why = why.filter(|r| !r.is_empty()).map(str::to_owned);
    let why = why.unwrap_or_else(|| format!("waits on task {blocker}"));
    let o = (request.operation_id, Uuid::nil(), why.as_str(), now(state)?);
    let at = (project, workspace, task, record.revision);
    let again = override_limit(state, user, o, at, code).await?;
    Ok(again.blocked().map_or(outcome, Outcome::refused))
}
/// Records the override of the limit hold `code` ([`replacement::override_budget`]) and assesses
/// the task again. It releases nothing: the stopped attempt keeps its claim until a replacement.
pub(super) async fn override_limit(
    state: &AppState,
    user: &User,
    (operation, attempt, reason, now): (Uuid, Uuid, &str, u64),
    (project, workspace, task, revision): (Uuid, Uuid, Uuid, u64),
    code: &'static str,
) -> Result<replacement::Assessment> {
    let lineage = aq_admission::transport::task_lineage_id(project, workspace, task);
    let spent = match lineage {
        Ok(l) => crate::observations::budget::lineage(state, l, None)
            .await
            .ok(),
        Err(_) => None,
    };
    let spent = spent.flatten().and_then(|b| b.snapshot().spent_microunits);
    let actor = (!user.email.is_empty()).then(|| user.email.clone());
    let o = holds::Override {
        operation_id: operation,
        attempt_id: attempt,
        hold_code: String::new(),
        reason: reason.into(),
        actor: actor.unwrap_or_else(|| format!("supervisor session {}", user.id)),
        recorded_at_ms: i64::try_from(now).map_err(|_| AppError::Internal)?,
        spent_microunits: spent.and_then(|s| i64::try_from(s).ok()),
    };
    replacement::override_budget(state, (project, task), code, o, revision).await
}

/// Records the owner's override of a `startup_over_limit` refusal of `task`.
/// `false` when the task has no such refusal.
async fn override_startup(
    state: &AppState,
    user: &User,
    (p, request): (&Retry, &ActionRequest),
    task: Uuid,
    now: u64,
) -> Result<bool> {
    if !crate::role_settings::tables(state) {
        return Ok(false);
    }
    let reason = request.reason.as_deref().map(str::trim);
    let reason = reason.filter(|r| !r.is_empty()).unwrap_or(NO_REASON);
    let actor = (!user.email.is_empty()).then(|| user.email.clone());
    let actor = actor.unwrap_or_else(|| format!("supervisor session {}", user.id));
    let owner = aq_role_settings::refusals::StartupOverride {
        operation_id: p.operation_id,
        reason,
        actor: &actor,
        recorded_at_ms: i64::try_from(now).map_err(|_| AppError::Internal)?,
    };
    let held = aq_role_settings::refusals::override_startup(&state.store.pool, task, owner).await;
    held.map_err(crate::role_settings::error)
}

async fn execute(
    state: &AppState,
    runtime: &ReadRuntime,
    user: &User,
    request: &ActionRequest,
    p: Retry,
) -> Outcome {
    let run = async {
        let task = request.subject.id.parse().map_err(|_| invalid())?;
        let anchor = owner_retry::anchor(&state.store.pool, p.operation_id)
            .await
            .map_err(crate::error::db)?;
        if let Some(previous) = anchor
            .as_ref()
            .filter(|a| a.released)
            .and_then(|a| a.predecessor)
        {
            return Ok(released(previous, true));
        }
        let prior_override = anchor.as_ref().is_some_and(|a| a.overridden);
        if anchor.as_ref().is_some_and(|a| a.expired((state.clock)())) {
            return expire_retry(state, p.operation_id, task).await;
        }
        if user.role != crate::store::Role::Owner {
            return Ok(Outcome::pending());
        }
        let (task, raw, revision, workspace) = match fresh(state, runtime, user, request, &p).await
        {
            Ok(Ok(fresh)) => fresh,
            Ok(Err(_)) if prior_override => return Ok(override_confirmed(task)),
            Ok(Err(outcome)) => return Ok(outcome),
            Err(AppError::Forbidden(_)) if anchor.is_some() => return Ok(Outcome::unknown()),
            Err(error) => return Err(error),
        };
        if raw["task_state"] != "active" {
            return Ok(rejected());
        }
        if let Some(anchor) = &anchor
            && !anchor
                .matches(&state.store.pool, task, revision)
                .await
                .map_err(|_| AppError::Internal)?
        {
            return Ok(stale_or_overridden(task, prior_override));
        }
        // Conflicts need a worker; rerunnable holds stay with delivery.
        let now = now(state)?;
        let mut assessment = retry_assessment(state, task, now, revision).await?;
        let exhausted = if explicit_reason(request) {
            holds::current(&state.store.pool, p.project_id, task)
                .await
                .map_err(|_| AppError::Internal)?
                .is_some_and(|h| {
                    matches!(
                        h.reason.as_str(),
                        "lineage_retry_budget_exhausted" | "retained_integration_attempt_exhausted"
                    )
                })
                || assessment.blocked() == Some("lineage_retry_budget_exhausted")
        } else {
            false
        };
        let retained = assessment.blocked() == Some("retained_integration_attempt_exhausted");
        if retained && !explicit_reason(request) {
            return Ok(Outcome::refused("retained_integration_attempt_exhausted"));
        }
        if p.fresh
            && retained
            && retained_revision::unrecoverable(state, p.project_id, task).await?
        {
            return unrecoverable_start(
                state,
                user,
                request,
                &p,
                (task, revision),
                anchor.as_ref(),
            )
            .await;
        }
        let recorded_conflict = held_conflict_needs_worker(state, task).await?;
        let found = if p.fresh || recorded_conflict {
            None
        } else {
            match held_source_conflict(state, request, &p, task).await? {
                Ok(found) => found,
                Err(refusal) => return Ok(refusal),
            }
        };
        let source_conflict = recorded_conflict || found.is_some();
        let conflict = match &found {
            Some(Found::Migration(conflict)) => Some(conflict),
            _ => None,
        };
        let worker_repair = source_conflict || exhausted || retained;
        // A held result whose attempt sits on a node with no fresh slot report: no worker
        // reports or settles it again, so a delivery rerun alone would only hold it again.
        let offline = if !p.fresh && !worker_repair && held_delivery(state, task).await? {
            crate::profiled_execution::stopped_settlement::offline_holder(state, task).await?
        } else {
            None
        };
        if let Some(holder) = offline.as_ref().filter(|h| !h.stop_proven) {
            return Ok(offline_stop_not_proven(holder));
        }
        let offline_release = offline
            .as_ref()
            .is_some_and(crate::profiled_execution::stopped_settlement::OfflineHolder::releasable);
        if !p.fresh
            && !worker_repair
            && !offline_release
            && let Some(rerun) = rerun_held_delivery(state, task, now).await?
        {
            return Ok(rerun.outcome());
        }
        let owner_operation = anchor.as_ref().map(|_| p.operation_id);
        // B4 checks stop, source and effects for the same predecessor as the scheduler.
        let held = assessment.blocked();
        if held == Some(replacement::OWNER_QUESTION_PENDING) {
            return Ok(Outcome::refused(replacement::OWNER_QUESTION_PENDING));
        }
        let quarantine = held == Some("stall_quarantined");
        if quarantine && !explicit_reason(request) {
            return Ok(Outcome::refused("stall_quarantined"));
        }
        let predecessor = anchor.as_ref().and_then(|a| a.predecessor);
        let abandoned =
            if matches!(assessment, replacement::Assessment::Fresh) && predecessor.is_some() {
                let mut conn = state.store.pool.acquire().await.map_err(crate::error::db)?;
                abandoned_attempt(&mut conn, task, predecessor).await?
            } else {
                None
            };
        let fresh =
            p.fresh && abandoned.is_none() && !stale_base(state, p.project_id, task, held).await?;
        // The exact proof a failed checkpoint's recovery still misses, if that is the case.
        let mut missing = None;
        // Quarantine masks these same proof gaps. Recover before the override,
        // which is committed only when the ordinary replacement checks pass.
        if !fresh
            && matches!(
                assessment,
                replacement::Assessment::Blocked(
                    "replacement_effects_unreconciled"
                        | "replacement_source_retention_unknown"
                        | "stall_quarantined"
                )
            )
        {
            missing = Box::pin(
                crate::profiled_execution::settlement::recover_held_for_retry_exact(
                    state,
                    task,
                    anchor.as_ref().and_then(|a| a.predecessor),
                    owner_operation,
                ),
            )
            .await?;
            assessment = retry_assessment(state, task, now, revision).await?;
        }
        if fresh {
            return fresh_start(
                state,
                user,
                request,
                &p,
                (task, revision),
                assessment,
                anchor.as_ref(),
            )
            .await;
        }
        let at = (p.project_id, task);
        let limit = sql::limit_hold(&state.store.pool, at, &assessment).await;
        let limit = limit.map_err(|_| AppError::Internal)?;
        let limit = match assessment.blocked() {
            _ if quarantine => Some("stall_quarantined"),
            // Delivery holds a result of a proven-stopped offline attempt that waits on no
            // decision only delivery can make: the owner's retry overrides it like a policy hold.
            Some("delivery_result_held") if offline_release && limit.is_none() => {
                Some("delivery_policy_held")
            }
            // A verified source conflict needs one integration attempt from the retained head,
            // whatever delivery held the result for. Its override keeps the return count.
            Some("returns_exhausted" | "delivery_policy_held" | "delivery_result_held")
                if source_conflict =>
            {
                Some(holds::SOURCE_CONFLICT_INTEGRATION)
            }
            _ => limit,
        };
        if let Some(code) = limit {
            if code == "retained_integration_attempt_exhausted" {
                if !explicit_reason(request) {
                    return Ok(Outcome::refused(code));
                }
                if let Some(refused) =
                    retained_revision::refusal(state, p.project_id, task, &raw).await?
                {
                    return Ok(refused);
                }
            }
            let reason = request.reason.as_deref().map(str::trim);
            let reason = reason.filter(|r| !r.is_empty()).unwrap_or(NO_REASON);
            let reason = match (code, &conflict) {
                (holds::SOURCE_CONFLICT_INTEGRATION, Some(c)) => {
                    conflict_reason(reason, &c.summary())
                }
                (holds::SOURCE_CONFLICT_INTEGRATION, None) => conflict_reason(
                    reason,
                    "delivery recorded a pull request conflict on the retained head",
                ),
                _ => reason.to_owned(),
            };
            let predecessor = anchor.as_ref().and_then(|a| a.predecessor);
            let o = (
                p.operation_id,
                predecessor.unwrap_or_default(),
                reason.as_str(),
                now,
            );
            let at = (p.project_id, workspace, task, revision);
            assessment = Box::pin(override_limit(state, user, o, at, code)).await?;
        }
        let retained_override = limit == Some("retained_integration_attempt_exhausted")
            || (prior_override && retained_revision::applies(state, p.operation_id).await?);
        // Startup text can exceed its limit before the first attempt or after
        // a delivery return adds comments. Override it whenever retry is allowed.
        let startup = matches!(
            assessment,
            replacement::Assessment::Fresh | replacement::Assessment::Replace(_)
        ) && override_startup(state, user, (&p, request), task, now).await?;
        // Review M-5: a refusal names its reason code on the receipt (spec 0004 item 10).
        let r = match &assessment {
            replacement::Assessment::Replace(r) => r,
            replacement::Assessment::Blocked(code) => {
                let code = match *code {
                    "replacement_effects_unreconciled" | "replacement_source_retention_unknown" => {
                        missing.unwrap_or(*code)
                    }
                    code => code,
                };
                return Ok(
                    if owner_retry::wait_on(&state.store.pool, owner_operation, code)
                        .await
                        .map_err(crate::error::db)?
                    {
                        Outcome::pending()
                    } else {
                        Outcome::refused(code)
                    },
                );
            }
            // Fresh scheduling already proved that no current execution needs
            // replacement. Record the renewed integration permission itself.
            replacement::Assessment::Fresh if retained_override => {
                let Some(predecessor) = predecessor else {
                    return Ok(Outcome::refused(
                        "retained_integration_predecessor_unavailable",
                    ));
                };
                let mut tx = state.store.pool.begin().await.map_err(crate::error::db)?;
                let created = record_retry_release(
                    &mut tx,
                    p.operation_id,
                    task,
                    predecessor,
                    false,
                    (state.clock)(),
                )
                .await?;
                tx.commit().await.map_err(crate::error::db)?;
                return Ok(released(predecessor, created));
            }
            replacement::Assessment::Fresh if limit.is_some() || prior_override || startup => {
                return Ok(override_confirmed(task));
            }

            replacement::Assessment::Fresh => {
                let binding = crate::project_bindings::current(state, p.project_id).await?;
                if super::source_waits::refresh(state, &binding.binding, task, true).await? {
                    return Ok(override_confirmed(task));
                }
                // Abandonment ends the old lineage. Retry acknowledges the fresh
                // start without releasing anything or manufacturing an attempt.
                if let (Some(predecessor), Some(expired_result)) = (predecessor, abandoned) {
                    if expired_result && let Some(operation) = owner_operation {
                        let mut tx = state.store.pool.begin().await.map_err(crate::error::db)?;
                        let created = record_retry_release(
                            &mut tx,
                            operation,
                            task,
                            predecessor,
                            false,
                            (state.clock)(),
                        )
                        .await?;
                        tx.commit().await.map_err(crate::error::db)?;
                        return Ok(released(predecessor, created));
                    }
                    return Ok(override_confirmed(task));
                }
                return Ok(Outcome::refused("task_has_no_attempt"));
            }
        };
        if let Some(anchor) = &anchor
            && anchor.predecessor != Some(r.predecessor)
        {
            return Ok(stale_or_overridden(task, prior_override));
        }
        // A successor held because its handoff predecessor never started and left
        // nothing to inherit: the retry settles that predecessor (its receipt).
        crate::profiled_execution::handoff::settle_nonstart(
            state,
            task,
            r.predecessor,
            p.operation_id,
        )
        .await?;
        let created = replacement::release_counted(state, task, r, None, owner_operation).await?;
        let mut conn = state.store.pool.acquire().await.map_err(crate::error::db)?;
        let mut outcome = released_by(&mut conn, p.operation_id, r.predecessor, created).await?;
        match found.as_ref().filter(|_| created) {
            Some(Found::Migration(conflict)) => {
                outcome.receipt_refs.extend(conflict_receipts(conflict));
            }
            Some(Found::Recorded(recorded)) => {
                outcome.receipt_refs.extend(recorded_receipts(recorded));
            }
            None => {}
        }
        with_admission_wait(&mut conn, task, (state.clock)(), outcome).await
    };
    let outcome = async {
        let outcome = run.await?;
        retained_revision::record(state, request, &p, outcome).await
    }
    .await;
    outcome.unwrap_or_else(|error| {
        if let AppError::Conflict(reason) = &error
            && reason == replacement::OWNER_QUESTION_PENDING
        {
            return Outcome::refused(replacement::OWNER_QUESTION_PENDING);
        }
        existing::failure(error)
    })
}
