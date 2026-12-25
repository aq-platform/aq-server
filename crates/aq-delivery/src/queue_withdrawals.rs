//! Merge-gate withdrawals from the forge's merge queue (task daa6cfd5).
//!
//! When a merge gate holds a result after AQ enqueued its pull request,
//! delivery takes the entry back out ([`crate::commands::Delivery::withdraw_from_queue`]).
//! GitHub reports that removal as `manual`, exactly like an owner's or a
//! supervisor's dequeue, so each withdrawal AQ starts is recorded here, with
//! a task comment, and shown in `task.work` readiness and
//! `result.publication.show` until it is resolved.
//!
//! A transient hold keeps the merge operation pending. When it clears and
//! the head is unchanged, the same operation re-enqueues that head once and
//! resolves the record (`re_enqueued`). Any other hold stays a named
//! delivery hold whose `required_action` says what must happen.
use serde_json::{Value, json};
use sqlx::{PgConnection, Postgres, Row, Transaction};
use uuid::Uuid;

/// The readiness code of an unresolved withdrawal.
pub const CODE: &str = "aq_merge_gate_withdrawal";

/// The reason of a withdrawal `branch.publish` made: the pull request was in
/// the merge queue at the head of an earlier result of the same task, which
/// the result being published supersedes. GitHub refuses pushes to a queued
/// pull request's branch, so delivery takes the stale entry out first and the
/// new head goes through the normal checks and merge, which enqueue it again.
/// The removed head is not fenced: this is not an owner or supervisor dequeue.
pub const SUPERSEDED: &str = "superseded_by_new_result";

/// The merge-gate holds that can clear without anyone acting: a prerequisite
/// task is delivered, or a fix-forward repair finishes. Graph's settlement
/// conflicts (`graph_version_conflict`, `graph_completion_receipt_conflict`)
/// are released only by the task's owner.
const TRANSIENT: &[&str] = &["task_dependencies_unmet"];

/// Whether a merge-gate hold can clear on its own.
pub fn transient(reason: &str) -> bool {
    TRANSIENT.contains(&reason)
}

/// One withdrawal AQ made.
pub struct Withdrawal<'a> {
    /// The `pull_request.merge` operation that enqueued and withdrew it.
    pub operation: Uuid,
    /// GitHub's `enqueuedAt` (ms) of the withdrawn entry.
    pub enqueued_at_ms: i64,
    pub project: Uuid,
    pub task: Uuid,
    pub attempt: Uuid,
    pub result: Uuid,
    pub task_version: i64,
    pub pull_request: u64,
    pub head: &'a str,
    pub reason: &'a str,
    pub now_ms: i64,
}

/// Record `w` once, with a task comment. A replay of the same withdrawal
/// records nothing again. Returns whether it recorded the withdrawal.
pub async fn record(db: &mut Transaction<'_, Postgres>, w: &Withdrawal<'_>) -> sqlx::Result<bool> {
    let transient = transient(w.reason);
    let recorded = sqlx::query(
        "INSERT INTO delivery_queue_withdrawals(operation_id,enqueued_at_ms,project_id,task_id,
             attempt_id,result_id,result_revision,task_version,pull_request,head,reason,transient,
             withdrawn_at_ms)
         VALUES($1,$2,$3,$4,$5,$6,
             (SELECT report_digest FROM profiled_result_reports WHERE report_id=$6),$7,$8,$9,$10,$11,$12)
         ON CONFLICT DO NOTHING",
    )
    .bind(w.operation)
    .bind(w.enqueued_at_ms)
    .bind(w.project)
    .bind(w.task)
    .bind(w.attempt)
    .bind(w.result)
    .bind(w.task_version)
    .bind(i64::try_from(w.pull_request).unwrap_or(i64::MAX))
    .bind(w.head)
    .bind(w.reason)
    .bind(transient)
    .bind(w.now_ms)
    .execute(&mut **db)
    .await?
    .rows_affected()
        > 0;
    if !recorded {
        return Ok(false);
    }
    let body = if w.reason == SUPERSEDED {
        format!(
            "AQ delivery withdrew pull request #{} at head `{}` from the merge queue: result {} supersedes that head, and GitHub refuses pushes to a queued pull request's branch (publication operation {}). GitHub reports this removal as manual; it was not an owner or supervisor dequeue. AQ publishes the new head, and its normal checks and merge put the pull request back in the merge queue.",
            w.pull_request, w.head, w.result, w.operation,
        )
    } else {
        let next = if transient {
            "AQ re-enqueues the same head once by itself when the hold clears and the head is unchanged."
        } else {
            "This hold does not clear by itself; see required_action in task.work readiness."
        };
        format!(
            "AQ delivery withdrew pull request #{} at head `{}` from the merge queue: merge gate hold `{}` (result {}, merge operation {}). GitHub reports this removal as manual; it was not an owner or supervisor dequeue. {next}",
            w.pull_request, w.head, w.reason, w.result, w.operation,
        )
    };
    let at = chrono::DateTime::from_timestamp_millis(w.now_ms)
        .ok_or_else(|| sqlx::Error::Protocol("withdrawal time out of range".into()))?;
    aq_task_comments::add_in_tx(
        db,
        Uuid::new_v5(
            &w.operation,
            format!("queue-withdrawal:{}", w.enqueued_at_ms).as_bytes(),
        ),
        aq_task_comments::Thread {
            project_id: w.project,
            task_id: w.task,
        },
        &aq_task_comments::Author::System {
            component: "delivery".into(),
        },
        &body,
        at,
    )
    .await
    .map_err(|error| sqlx::Error::Protocol(format!("withdrawal comment: {error:?}")))?;
    Ok(true)
}

/// A pending withdrawal of `operation` whose hold changed into one that does
/// not clear by itself: the record names the new hold.
pub async fn escalate(db: &mut PgConnection, operation: Uuid, reason: &str) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE delivery_queue_withdrawals SET reason=$2,transient=false
         WHERE operation_id=$1 AND resolved_at_ms IS NULL AND transient",
    )
    .bind(operation)
    .bind(reason)
    .execute(db)
    .await?;
    Ok(())
}

/// The hold of `operation`'s withdrawal cleared: it hands the same head back
/// to the merge queue. Returns how many withdrawals this resolved.
pub async fn re_enqueued(db: &mut PgConnection, operation: Uuid, now_ms: i64) -> sqlx::Result<u64> {
    Ok(sqlx::query(
        "UPDATE delivery_queue_withdrawals SET resolved_at_ms=$2,resolution='re_enqueued'
         WHERE operation_id=$1 AND resolved_at_ms IS NULL",
    )
    .bind(operation)
    .bind(now_ms)
    .execute(db)
    .await?
    .rows_affected())
}

/// The unresolved withdrawals of `task`, newest first, as readiness reasons
/// (`blocker_owner` `aq_delivery`, `hold_code` the merge gate's hold). A
/// withdrawal stops showing once it is resolved, once its result merged,
/// once a later merge operation of the task started, or once an owner or
/// supervisor closed or dequeued the pull request after it.
pub async fn open(db: &mut PgConnection, task: Uuid) -> sqlx::Result<Vec<Value>> {
    let rows = sqlx::query(
        "SELECT w.*, COALESCE(o.status='running',false) AS running
         FROM delivery_queue_withdrawals w
         LEFT JOIN playbook_host_operations o ON o.operation_id=w.operation_id
         WHERE w.task_id=$1 AND w.resolved_at_ms IS NULL
           AND NOT EXISTS(SELECT 1 FROM delivery_merge_evidence m WHERE m.result_id=w.result_id)
           AND NOT EXISTS(SELECT 1 FROM playbook_host_operations l
               WHERE l.command_name='pull_request.merge' AND l.subject_id=w.task_id::text
                 AND l.operation_id<>w.operation_id AND l.created_at_ms>w.withdrawn_at_ms)
           AND NOT EXISTS(SELECT 1 FROM pull_request_interventions i
               WHERE i.project_id=w.project_id AND i.number=w.pull_request
                 AND i.recorded_at_ms>=w.withdrawn_at_ms)
         ORDER BY w.withdrawn_at_ms DESC, w.operation_id LIMIT 8",
    )
    .bind(task)
    .fetch_all(db)
    .await?;
    Ok(rows.iter().map(view).collect())
}

fn view(r: &sqlx::postgres::PgRow) -> Value {
    let reason: String = r.get("reason");
    let head: String = r.get("head");
    let pr: i64 = r.get("pull_request");
    let operation: Uuid = r.get("operation_id");
    let withdrawn: i64 = r.get("withdrawn_at_ms");
    let waits = r.get::<bool, _>("transient") && r.get::<bool, _>("running");
    let (wake, action) = if reason == SUPERSEDED {
        (
            "publication_then_merge",
            format!(
                "None: a newer result superseded head {head} of pull request #{pr}. AQ publishes the new head, and its normal checks and merge put the pull request back in the merge queue."
            ),
        )
    } else if waits {
        (
            "merge_gate_hold_clears",
            format!(
                "None: AQ re-enqueues head {head} of pull request #{pr} once by itself when the {reason} hold clears and the head is unchanged."
            ),
        )
    } else if reason.starts_with("graph_") {
        (
            "owner_action",
            format!(
                "The task's owner must resolve the Graph completion conflict ({reason}); then confirm task.retry with enqueue to put head {head} of pull request #{pr} back in the merge queue."
            ),
        )
    } else {
        (
            "owner_action",
            format!(
                "Merge operation {operation} ended before the {reason} hold cleared. Resolve the hold, then confirm task.retry with enqueue to put head {head} of pull request #{pr} back in the merge queue."
            ),
        )
    };
    let message = if reason == SUPERSEDED {
        format!(
            "AQ delivery withdrew pull request #{pr} at head {head} from the merge queue at {withdrawn} ms because a newer result superseded it (publication operation {operation}). GitHub reports this removal as manual; it was not an owner or supervisor dequeue."
        )
    } else {
        format!(
            "AQ's merge gate withdrew pull request #{pr} at head {head} from the merge queue at {withdrawn} ms because of {reason} (merge operation {operation}). GitHub reports this removal as manual; it was not an owner or supervisor dequeue."
        )
    };
    json!({
        "code": CODE,
        "blocker_owner": "aq_delivery",
        "hold_code": reason,
        "hold_reason": reason,
        "transient": r.get::<bool, _>("transient"),
        "task_id": r.get::<Uuid, _>("task_id"),
        "result_id": r.get::<Uuid, _>("result_id"),
        "result_revision": r.get::<Option<String>, _>("result_revision"),
        "task_version": r.get::<i64, _>("task_version"),
        "attempt_id": r.get::<Uuid, _>("attempt_id"),
        "operation_id": operation,
        "pull_request": pr,
        "head": head,
        "withdrawn_at_ms": withdrawn,
        "wake_condition": wake,
        "required_action": action,
        "message": message,
    })
}
