//! The single result-ready announcement owned by a verified external merge.
use super::*;

const MERGE_RESOLVES: [&str; 3] = ["not_mergeable", "publish_conflict", "checks_timed_out"];

/// Schedule in the receipt transaction, or repair one existing receipt. A
/// replay after completion still answers with the original receipt and event.
pub async fn schedule(db: &mut PgConnection, operation: Uuid, now: i64) -> sqlx::Result<Value> {
    sqlx::query(
        "INSERT INTO delivery_external_merge_replays(operation_id,queued_at_ms)
         SELECT x.operation_id,$2 FROM delivery_external_merges x
         JOIN execution_attempts a USING(attempt_id)
         JOIN profiled_result_heads h USING(attempt_id)
         WHERE x.operation_id=$1 AND h.report_id=x.report_id AND a.holds_task
           AND NOT EXISTS (SELECT 1 FROM delivery_decisions d
                           WHERE d.result_id=x.report_id AND d.decision<>'held')
         ON CONFLICT(operation_id) DO NOTHING",
    )
    .bind(operation)
    .bind(now)
    .execute(&mut *db)
    .await?;
    sqlx::query_scalar(
        "SELECT jsonb_build_object('state', CASE
              WHEN d.decision='completed' THEN 'completed'
              WHEN NOT a.holds_task OR h.report_id IS DISTINCT FROM x.report_id
                 OR d.decision<>'held' THEN 'inactive'
              WHEN q.event_id IS NOT NULL THEN 'announced'
              WHEN (d.decision='held' AND (d.reason=ANY($2)) IS NOT TRUE)
               OR EXISTS (SELECT 1 FROM review_subjects s JOIN human_decision_requests r USING(subject_digest)
                          WHERE s.report_id=x.report_id AND r.state='pending') THEN 'held'
              WHEN q.operation_id IS NOT NULL THEN 'queued'
              ELSE 'inactive' END, 'event_id', q.event_id)
         FROM delivery_external_merges x JOIN execution_attempts a USING(attempt_id)
         LEFT JOIN profiled_result_heads h USING(attempt_id)
         LEFT JOIN delivery_decisions d ON d.result_id=x.report_id
         LEFT JOIN delivery_external_merge_replays q USING(operation_id)
         WHERE x.operation_id=$1",
    )
    .bind(operation)
    .bind(&MERGE_RESOLVES[..])
    .fetch_one(db)
    .await
}

/// Probe a bounded page, passing through the same event outbox and fan-out as
/// ordinary delivery. Historical holds remain intact. The forge merge resolves
/// delivery failures, while independent owner decisions still gate admission.
pub(super) async fn plan(
    db: &mut PgConnection,
    namespace: (Uuid, i64),
    operations: &dyn DeliveryOps,
    (project, limit): (Option<Uuid>, u32),
    timing: (i64, i64),
    planned: &mut Planned,
) -> Result<()> {
    let candidates = sqlx::query_as::<_, (Uuid, Uuid, Uuid, Uuid, Uuid, Uuid)>(
        "SELECT q.operation_id,x.task_id,x.attempt_id,x.report_id,m.project_id,
                (l.execution_spec#>>'{task,workspace_id}')::uuid
         FROM delivery_external_merge_replays q JOIN delivery_external_merges x USING(operation_id)
         JOIN delivery_merge_evidence m USING(operation_id)
         JOIN execution_attempts a ON a.attempt_id=x.attempt_id AND a.task_id=x.task_id
         JOIN nodes n ON n.id=a.node_id
         JOIN profiled_launches l ON l.attempt_id=a.attempt_id
         JOIN profiled_authority_hot ah ON ah.attempt_id=a.attempt_id
         JOIN profiled_result_heads h ON h.attempt_id=a.attempt_id AND h.report_id=x.report_id
         JOIN profiled_result_reports r ON r.report_id=h.report_id
         JOIN delivery_git_grants g ON g.attempt_id=a.attempt_id
         JOIN delivery_pushed_results p ON p.report_id=h.report_id AND p.attempt_id=a.attempt_id
         LEFT JOIN delivery_tasks t ON t.task_id=x.task_id
         LEFT JOIN delivery_decisions d ON d.result_id=x.report_id
         WHERE q.event_id IS NULL AND ($1::uuid IS NULL OR m.project_id=$1)
           AND l.execution_spec#>>'{lifecycle,project_id}'=m.project_id::text
           AND x.receipt#>>'{identity,revision}'=r.report_digest
           AND x.receipt#>>'{identity,repository_id}'=g.repository_id::text
           AND p.head=m.expected_head_sha AND p.task_ref='refs/heads/aq/'||x.task_id::text
           AND convert_from(r.report_bytes,'UTF8')::jsonb->>'outcome'='success'
           AND a.holds_task AND n.revoked_at IS NULL AND ah.state->'revoked'='false'::jsonb
           AND ah.state->>'cancellation_id' IS NULL AND ah.state#>>'{stop,kind}'='stopped'
           AND (d.result_id IS NULL OR (d.decision='held' AND d.reason=ANY($3)))
           AND NOT EXISTS (SELECT 1 FROM review_subjects s JOIN human_decision_requests review USING(subject_digest)
                           WHERE s.report_id=x.report_id AND review.state='pending')
         ORDER BY GREATEST(q.queued_at_ms, COALESCE(t.checked_at_ms,0)), q.operation_id
         LIMIT $2 FOR UPDATE OF q SKIP LOCKED",
    )
    .bind(project)
    .bind(i64::from(limit))
    .bind(&MERGE_RESOLVES[..])
    .fetch_all(&mut *db)
    .await?;
    for (operation, task_id, attempt_id, result_id, project_id, workspace_id) in candidates {
        let pending = Pending {
            task_id,
            attempt_id,
            result_id,
            project_id,
            workspace_id,
        };
        let mut savepoint = db.begin().await?;
        let check =
            existing_emission(&mut savepoint, namespace, operations, &pending, timing).await;
        match check {
            Ok(Some(emitted)) if !emitted.run_unfinished => {
                savepoint.commit().await?;
                planned.due.push(Due {
                    pending,
                    facts: format!("external_merge/{operation}"),
                    redispatch: None,
                    external_merge: Some(operation),
                });
                continue;
            }
            Ok(Some(_)) => {
                savepoint.commit().await?;
                planned.waiting += 1;
                planned.wakes.push((task_id, Wake::RunFinishes));
            }
            Ok(None) => savepoint.commit().await?,
            Err(error) => {
                savepoint.rollback().await?;
                planned.failed.push(Failed {
                    pending: Some(pending),
                    error,
                });
            }
        }
        checked(db, task_id, timing.0).await?;
    }
    Ok(())
}

async fn existing_emission(
    db: &mut PgConnection,
    namespace: (Uuid, i64),
    operations: &dyn DeliveryOps,
    pending: &Pending,
    timing: (i64, i64),
) -> Result<Option<ResultEmission>> {
    let Some(target) = operations.target(pending.project_id).await? else {
        return Ok(None);
    };
    let ids = (
        pending.project_id,
        pending.task_id,
        pending.attempt_id,
        pending.result_id,
    );
    if aq_delivery::external_merge::replay(db, ids, &target)
        .await
        .map_err(|_| crate::Error::Unknown)?
        .is_none()
    {
        return Ok(None);
    }
    Ok(Some(emission(db, namespace, pending, timing, true).await?))
}
