//! Task a013e310: a playbook `pull_request.merge` recorded the merge of a
//! retained result (aq-worker task f13f3ebb, PR 233), but the operation never
//! completed, so the playbook never reached `work.complete`. The result kept
//! no delivery decision, its attempt held the task, and
//! `result.delivery.merged` refused because the merge was already recorded.
//!
//! The recorded merge is the delivery. [`settle_recorded_merge`] runs the
//! settlement `work.complete` runs and records its decision, once per result.
//! [`settle_recorded_merges`] finds the results stuck like this, and a merge
//! operation whose recorded merge has settled its result answers `merged`
//! ([`merge_settled`]), so the playbook run finishes.
use super::{Decision, DeliverySettlement, Settled, decision, record};
use crate::Result;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

/// Grace for an already running merge operation or announced delivery replay
/// before reconciliation settles directly from its recorded merge.
pub const RECORDED_MERGE_GRACE_MS: i64 = 10 * 60 * 1000;

/// Settles `result` of `task` from its recorded merge as `work.complete`
/// does: the server's settlement (with all of its fences) and then the
/// `completed` decision. Idempotent: a result with a decision is not settled
/// again, and its decision is answered. Exact merge evidence supersedes delivery
/// holds. Returns the decision on the result
/// afterwards: `None` when no merge of it is recorded or the settlement is
/// still pending (a later call replays it).
pub async fn settle_recorded_merge(
    port: &dyn DeliverySettlement,
    pool: &PgPool,
    now_ms: i64,
    (task, result): (Uuid, Uuid),
) -> Result<Option<String>> {
    let mut tx = crate::bridge_tx(pool).await?;
    let merged = verified_merge(&mut tx, task, result).await?;
    let decided = decision(&mut tx, result).await?;
    tx.commit().await?;
    let Some(merged) = merged else {
        return Ok(None);
    };
    if decided.as_deref().is_some_and(|d| d != "held") {
        return Ok(decided);
    }
    let mut tx = crate::bridge_tx(pool).await?;
    let allowed = merge_holds_allow(&mut tx, task, result).await?;
    let mut original_hold: Option<serde_json::Value> = sqlx::query_scalar(
        "SELECT to_jsonb(d) FROM delivery_decisions d WHERE result_id=$1 AND decision='held'",
    )
    .bind(result)
    .fetch_optional(&mut *tx)
    .await?;
    let original_task_hold: Option<serde_json::Value> =
        sqlx::query_scalar("SELECT to_jsonb(h) FROM task_holds_current h WHERE task_id=$1")
            .bind(task)
            .fetch_optional(&mut *tx)
            .await?;
    let native_hold: Option<serde_json::Value> = sqlx::query_scalar(
        "SELECT to_jsonb(s) FROM profiled_auto_settlements s WHERE report_id=$1 AND disposition='held'",
    ).bind(result).fetch_optional(&mut *tx).await?;
    if let Some(native_hold) = native_hold {
        original_hold.get_or_insert_with(|| serde_json::json!({}))["native_settlement"] =
            native_hold;
    }
    tx.commit().await?;
    if !allowed {
        port.unsettled_merge(task, result, now_ms).await?;
        return Ok(decided);
    }
    if port.complete(result).await? == Settled::Completed {
        let d = Decision {
            task,
            result,
            decision: "completed",
            reason: None,
            detail: None,
            update_from_main: None,
        };
        let mut tx = crate::bridge_tx(pool).await?;
        sqlx::query("INSERT INTO delivery_merge_resolutions(result_id,original_hold,original_task_hold,merge_evidence,reason,resolved_at_ms)
            VALUES($1,$3,$4,$5,'superseded by verified merge receipt '||($5->>'operation_id'),$2)
            ON CONFLICT(result_id) DO NOTHING")
            .bind(result).bind(now_ms).bind(original_hold).bind(original_task_hold).bind(merged).execute(&mut *tx).await?;
        record(&mut tx, &d, now_ms).await?;
        // The completed task starts no further attempt, so no budget hold
        // remains to end. A setting-bound one would otherwise outlive the claim.
        sqlx::query("UPDATE task_holds SET cleared_at=to_timestamp($2::double precision/1000),cleared_by='task_closed'
            WHERE task_id=$1 AND cleared_at IS NULL AND reason=ANY($3)")
            .bind(task).bind(now_ms).bind(&MERGE_SUPERSEDES_TASK_HOLDS[..]).execute(&mut *tx).await?;
        tx.commit().await?;
    }
    let mut tx = crate::bridge_tx(pool).await?;
    let decided = decision(&mut tx, result).await?;
    tx.commit().await?;
    if decided.as_deref() != Some("completed") {
        port.unsettled_merge(task, result, now_ms).await?;
    }
    Ok(decided)
}

/// Reconciles current results with recorded external or queue merges, including
/// held and released attempts with stale delivery decisions. Running merge
/// operations and newly announced replays retain their grace period
/// ([`settle_recorded_merge`]). At most 16 per call, oldest merge first.
/// Returns the tasks completed.
pub async fn settle_recorded_merges(
    port: &dyn DeliverySettlement,
    pool: &PgPool,
    now_ms: i64,
    recorded_before_ms: i64,
) -> Result<Vec<Uuid>> {
    let mut tx = crate::bridge_tx(pool).await?;
    let stuck: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT m.task_id,m.result_id FROM delivery_merge_evidence m
         LEFT JOIN playbook_host_operations o ON o.operation_id=m.operation_id
         JOIN profiled_result_reports r ON r.report_id=m.result_id
         JOIN execution_attempts a ON a.attempt_id=r.attempt_id
         JOIN profiled_result_heads h ON h.attempt_id=a.attempt_id AND h.report_id=m.result_id
         LEFT JOIN delivery_tasks t ON t.task_id=m.task_id
         WHERE (o.operation_id IS NULL OR o.status<>'running' OR m.observed_at_ms<=$1)
           AND NOT EXISTS(SELECT 1 FROM delivery_external_merge_replays q
               WHERE q.operation_id=m.operation_id AND q.event_id IS NOT NULL
                 AND t.emitted_at_ms>$1)
           AND NOT EXISTS(SELECT 1 FROM delivery_decisions d WHERE d.result_id=m.result_id AND d.decision<>'held')
         ORDER BY GREATEST(m.observed_at_ms,COALESCE(t.checked_at_ms,0)),m.result_id LIMIT 16",
    )
    .bind(recorded_before_ms)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    let mut completed = Vec::new();
    for (task, result) in stuck {
        if completed.contains(&task) {
            continue;
        }
        sqlx::query(
            "INSERT INTO delivery_tasks(task_id,checked_at_ms) VALUES($1,$2)
            ON CONFLICT(task_id) DO UPDATE SET checked_at_ms=EXCLUDED.checked_at_ms",
        )
        .bind(task)
        .bind(now_ms)
        .execute(pool)
        .await?;
        match settle_recorded_merge(port, pool, now_ms, (task, result)).await {
            Ok(Some(d)) if d == "completed" => completed.push(task),
            Ok(_) => port.unsettled_merge(task, result, now_ms).await?,
            Err(error) => {
                port.unsettled_merge(task, result, now_ms).await?;
                tracing::warn!(%task, %result, %error, "recorded merge not settled yet")
            }
        }
    }
    Ok(completed)
}

/// Whether the merge that `operation` recorded for `result` has completed the
/// result. The operation then answers `merged` without another forge or Git
/// step, and the playbook's `work.complete` answers the recorded decision.
pub async fn merge_settled(db: &mut PgConnection, operation: Uuid, result: Uuid) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM delivery_merge_evidence m
           JOIN delivery_decisions d ON d.result_id=m.result_id
         WHERE m.operation_id=$1 AND m.result_id=$2 AND d.decision IN ('completed','evidence_only'))",
    )
    .bind(operation)
    .bind(result)
    .fetch_one(db)
    .await?)
}

/// Task 44e974bc: whether a merge of `request`'s exact pull request and head
/// recorded under another operation (an external merge receipt) has
/// completed `result`. A merge wait left running for that PR has nothing
/// left to dispatch and answers `merged`, as [`merge_settled`] does.
pub async fn merged_elsewhere_settled(
    db: &mut PgConnection,
    request: &serde_json::Value,
    result: Uuid,
) -> Result<bool> {
    let number = request["pull_request"].as_i64();
    let head = request["pull_request_head"]
        .as_str()
        .or_else(|| request["expected_head_sha"].as_str());
    let (Some(number), Some(head)) = (number, head) else {
        return Ok(false);
    };
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM delivery_merge_evidence m
           JOIN delivery_decisions d ON d.result_id=m.result_id
         WHERE m.result_id=$1 AND m.pull_request=$2 AND m.expected_head_sha=$3
           AND d.decision IN ('completed','evidence_only'))",
    )
    .bind(result)
    .bind(number)
    .bind(head)
    .fetch_one(db)
    .await?)
}

/// Delivery failures superseded by proof of delivery. Scope and owner gates are excluded.
pub const MERGE_SUPERSEDES: [&str; 14] = [
    "policy",
    "returns_exhausted",
    "not_mergeable",
    "publish_conflict",
    "checks_timed_out",
    "checks_failed",
    "merge_conflict",
    "pull_request_closed",
    "publication_stuck",
    "publication_refused",
    aq_delivery::retained_publication::HOST_REFUSAL_HOLD,
    aq_delivery::commands::PR_HEAD_HOLD,
    "supervisor_dequeued",
    "delivery_result_not_deliverable",
];

/// Task holds a verified merge of the exact result supersedes: delivery's own
/// holds, and the lineage budget holds. A budget hold only refuses a further
/// attempt or return, and a merged result needs neither (task 8852b35b: an
/// exhausted lineage whose stopped attempt held the task stayed pending after
/// its merge, waiting for a retry or return its budget forbade). Scope,
/// quarantine, question and pause holds still gate the settlement.
pub const MERGE_SUPERSEDES_TASK_HOLDS: [&str; 8] = [
    "returns_exhausted",
    "delivery_policy_held",
    "delivery_result_held",
    "lineage_retry_budget_exhausted",
    "lineage_cost_budget_exhausted",
    "never_granted_retry_bound_exhausted",
    "replacement_policy_retry_budget_exhausted",
    "replacement_policy_time_budget_exhausted",
];

/// Owner gates remain binding when exact merge evidence supersedes delivery policy.
/// The native settlement repeats this read under its result and authority locks.
pub async fn merge_holds_allow(db: &mut PgConnection, task: Uuid, result: Uuid) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT NOT EXISTS(SELECT 1 FROM delivery_decisions WHERE result_id=$1 AND decision='held'
             AND (reason=ANY($2)) IS NOT TRUE)
         AND NOT EXISTS(SELECT 1 FROM review_subjects s JOIN human_decision_requests r USING(subject_digest)
             WHERE s.report_id=$1 AND r.state='pending')
         AND NOT EXISTS(SELECT 1 FROM task_holds_current h
             WHERE h.task_id=$3 AND (h.reason=ANY($4)) IS NOT TRUE)
         AND NOT EXISTS(SELECT 1 FROM delivery_admission_active_holds h WHERE h.task_id=$3
             AND NOT EXISTS(SELECT 1 FROM delivery_admission_releases r
                 WHERE r.hold_id=h.hold_id AND r.result_id=$1
                   AND (h.mode='publish' OR EXISTS(SELECT 1 FROM delivery_merge_evidence m
                       WHERE m.result_id=$1 AND r.pull_request=m.pull_request
                         AND r.published_head=COALESCE((
                            SELECT x.published_head FROM delivery_approved_merge_dispatches x
                            WHERE x.operation_id=m.operation_id AND x.result_id=m.result_id
                              AND x.task_id=m.task_id AND x.pull_request=m.pull_request
                            LIMIT 1
                         ),m.expected_head_sha)))))",
    ).bind(result).bind(&MERGE_SUPERSEDES[..])
    .bind(task).bind(&MERGE_SUPERSEDES_TASK_HOLDS[..]).fetch_one(db).await?)
}

/// The protected-branch merge of exactly this retained result, with its evidence.
pub async fn verified_merge(
    db: &mut PgConnection,
    task: Uuid,
    result: Uuid,
) -> Result<Option<serde_json::Value>> {
    Ok(sqlx::query_scalar(concat!(
        "SELECT to_jsonb(m) FROM delivery_merge_evidence m\n",
        include_str!("retained_head.sql"),
        include_str!("verified_merge.sql"),
    ))
    .bind(result)
    .bind(task)
    .fetch_optional(db)
    .await?)
}

/// A recorded merge of `result` that is not its verified merge, for the
/// finding that explains why it cannot settle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MergeMismatch {
    pub operation_id: Uuid,
    pub pull_request: i64,
    /// The exact head the retained result names, when it can be read.
    pub retained_head: Option<String>,
    /// The head the pull request merged at.
    pub merged_head: String,
}

/// The latest recorded merge of `result` when none verifies the retained
/// result ([`verified_merge`]): `None` when a verified merge exists or no
/// merge is recorded.
pub async fn merge_mismatch(
    db: &mut PgConnection,
    task: Uuid,
    result: Uuid,
) -> Result<Option<MergeMismatch>> {
    if verified_merge(db, task, result).await?.is_some() {
        return Ok(None);
    }
    let row: Option<(Uuid, i64, Option<String>, String)> = sqlx::query_as(concat!(
        "SELECT m.operation_id,m.pull_request,COALESCE(p.head,retained.head),
                COALESCE(x.receipt#>>'{merged,pull_request_head}',m.expected_head_sha)
         FROM delivery_merge_evidence m\n",
        include_str!("retained_head.sql"),
        "LEFT JOIN delivery_external_merges x ON x.operation_id=m.operation_id
         WHERE m.result_id=$1 AND m.task_id=$2
         ORDER BY m.observed_at_ms DESC,m.operation_id LIMIT 1",
    ))
    .bind(result)
    .bind(task)
    .fetch_optional(db)
    .await?;
    Ok(row.map(
        |(operation_id, pull_request, retained_head, merged_head)| MergeMismatch {
            operation_id,
            pull_request,
            retained_head,
            merged_head,
        },
    ))
}
