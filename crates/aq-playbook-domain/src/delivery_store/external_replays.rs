//! The single result-ready announcement owned by a verified external merge.
use super::*;
use aq_delivery::retained_publication::Identity;
use serde_json::json;

const MERGE_RESOLVES: [&str; 3] = ["not_mergeable", "publish_conflict", "checks_timed_out"];

// Ending an obsolete merge wait must not let its external receipt pass
// the exact queue hold. Filter before LIMIT to avoid starving other work.
// Publication holds still stop the replay at branch.publish.
macro_rules! admission_blocked {
    () => {
        "EXISTS (SELECT 1 FROM delivery_admission_active_holds ahold
                 WHERE ahold.project_id=m.project_id AND ahold.task_id=x.task_id
                   AND ahold.mode='queue' AND x.receipt#>>'{merged,fit}'='exact'
                   AND NOT EXISTS (SELECT 1 FROM delivery_admission_releases approved
                       WHERE approved.hold_id=ahold.hold_id AND approved.result_id=x.report_id
                         AND approved.pull_request=m.pull_request
                         AND approved.published_head=m.expected_head_sha))"
    };
}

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
    sqlx::query_scalar(concat!(
        "SELECT jsonb_build_object('state', CASE
              WHEN d.decision='completed' THEN 'completed'
              WHEN NOT a.holds_task OR h.report_id IS DISTINCT FROM x.report_id
                 OR d.decision<>'held' THEN 'inactive'
              WHEN q.event_id IS NOT NULL THEN 'announced'
              WHEN ", admission_blocked!(), "
               OR (d.decision='held' AND (d.reason=ANY($2) OR ",
                    include_str!("stale_checks_hold.sql"), ") IS NOT TRUE)
               OR EXISTS (SELECT 1 FROM review_subjects s JOIN human_decision_requests r USING(subject_digest)
                          WHERE s.report_id=x.report_id AND r.state='pending') THEN 'held'
              WHEN q.operation_id IS NOT NULL THEN 'queued'
              ELSE 'inactive' END, 'event_id', q.event_id)
         FROM delivery_external_merges x JOIN delivery_merge_evidence m USING(operation_id)
         JOIN execution_attempts a ON a.attempt_id=x.attempt_id
         LEFT JOIN profiled_result_heads h ON h.attempt_id=x.attempt_id
         LEFT JOIN delivery_decisions d ON d.result_id=x.report_id
         LEFT JOIN delivery_external_merge_replays q USING(operation_id)
         WHERE x.operation_id=$1",
    ))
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
    (projects, limit): (Option<&[Uuid]>, u32),
    timing: (i64, i64),
    planned: &mut Planned,
) -> Result<()> {
    let candidates = sqlx::query_as::<_, (Uuid, Uuid, Uuid, Uuid, Uuid, Uuid, Option<Uuid>)>(concat!(
        "SELECT q.operation_id,x.task_id,x.attempt_id,x.report_id,m.project_id,
                (l.execution_spec#>>'{task,workspace_id}')::uuid,q.event_id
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
         WHERE (q.event_id IS NULL OR ",include_str!("lost_replay.sql"),") AND ($1::uuid[] IS NULL OR m.project_id=ANY($1))
           AND l.execution_spec#>>'{lifecycle,project_id}'=m.project_id::text
           AND x.receipt#>>'{identity,revision}'=r.report_digest
           AND x.receipt#>>'{identity,repository_id}'=g.repository_id::text
           AND p.head=m.expected_head_sha AND p.task_ref='refs/heads/aq/'||x.task_id::text
           AND convert_from(r.report_bytes,'UTF8')::jsonb->>'outcome'='success'
           AND a.holds_task AND n.revoked_at IS NULL AND ah.state->'revoked'='false'::jsonb
           AND ah.state->>'cancellation_id' IS NULL AND ah.state#>>'{stop,kind}'='stopped'
           AND (d.result_id IS NULL OR (d.decision='held' AND d.reason=ANY($3))
                OR ", include_str!("stale_checks_hold.sql"), ")
           AND NOT EXISTS (SELECT 1 FROM review_subjects s JOIN human_decision_requests review USING(subject_digest)
                           WHERE s.report_id=x.report_id AND review.state='pending')
           AND NOT ", admission_blocked!(), "
         ORDER BY GREATEST(q.queued_at_ms, COALESCE(t.checked_at_ms,0)), q.operation_id
         LIMIT $2 FOR UPDATE OF q SKIP LOCKED",
    ))
    .bind(projects)
    .bind(i64::from(limit))
    .bind(&MERGE_RESOLVES[..])
    .bind(namespace.0)
    .bind(namespace.1)
    .bind(cfg!(feature = "scoped_playbooks"))
    .fetch_all(&mut *db)
    .await?;
    for (operation, task_id, attempt_id, result_id, project_id, workspace_id, repair_of) in
        candidates
    {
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
                    facts: match repair_of {
                        Some(old) => format!("external_merge/{operation}/repair/{old}"),
                        None => format!("external_merge/{operation}"),
                    },
                    redispatch: None,
                    external_merge: Some(operation),
                    hold_digest: None,
                    repair_of,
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

/// An announced replay of a historical checks conflict uses the audited
/// verified-merge settlement when the playbook reaches work.complete.
pub(crate) async fn announced_checks_recovery(
    pool: &PgPool,
    task: Uuid,
    result: Uuid,
) -> sqlx::Result<bool> {
    sqlx::query_scalar(concat!(
        "SELECT EXISTS(SELECT 1 FROM delivery_external_merge_replays q
         JOIN delivery_external_merges x USING(operation_id)
         JOIN delivery_merge_evidence m USING(operation_id)
         JOIN delivery_decisions d ON d.result_id=m.result_id AND d.task_id=m.task_id
         WHERE x.report_id=$1 AND m.result_id=$1 AND m.task_id=$2
           AND q.event_id IS NOT NULL AND ",
        include_str!("stale_checks_hold.sql"),
        ")",
    ))
    .bind(result)
    .bind(task)
    .fetch_one(pool)
    .await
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

/// Evidence of a merge that the playbook itself has already performed.
pub struct PlaybookMerge {
    operation_id: Uuid,
    pull_request: i64,
    expected_head_sha: String,
    merge_sha: String,
}

pub async fn playbook_merge(pool: &PgPool, id: &Identity) -> sqlx::Result<Option<PlaybookMerge>> {
    sqlx::query_as::<_, (Uuid, i64, String, String)>(
        "SELECT operation_id,pull_request,expected_head_sha,merge_sha FROM delivery_merge_evidence
         WHERE result_id=$1 AND task_id=$2 AND attempt_id=$3
           AND NOT EXISTS (SELECT 1 FROM delivery_external_merges x
                           WHERE x.operation_id=delivery_merge_evidence.operation_id)
         ORDER BY observed_at_ms,operation_id LIMIT 1",
    )
    .bind(id.report_id)
    .bind(id.task_id)
    .bind(id.attempt_id)
    .fetch_optional(pool)
    .await
    .map(|row| {
        row.map(
            |(operation_id, pull_request, expected_head_sha, merge_sha)| PlaybookMerge {
                operation_id,
                pull_request,
                expected_head_sha,
                merge_sha,
            },
        )
    })
}

impl PlaybookMerge {
    pub fn answer(self, operation_id: Uuid, decision: Option<String>) -> Value {
        let Self {
            operation_id: operation,
            pull_request,
            expected_head_sha: head,
            merge_sha,
        } = self;
        let next = match decision.as_deref() {
            Some("completed") => "The result is settled from the recorded merge.",
            Some(_) => "The result already has another delivery decision.",
            None => "The settlement is pending; send the same report again.",
        };
        json!({"operation_id":operation_id,"verdict":"recorded","replayed_from":operation,
        "receipt":{"kind":"aq.delivery.playbook-merge","operation_id":operation,
            "pull_request":pull_request,"result_head":head,"merge_sha":merge_sha},
        "delivery_decision":decision,"next":next})
    }
}

/// Check the current authority under the caller's result and settlement locks.
pub enum Eligibility {
    Eligible(Option<String>),
    Refused(String),
}

pub async fn eligibility(db: &mut PgConnection, id: &Identity) -> sqlx::Result<Eligibility> {
    let refusal: Option<String> = sqlx::query_scalar(
        "SELECT CASE
           WHEN a.holds_task IS NOT TRUE THEN 'the attempt no longer holds its task'
           WHEN (ah.state#>>'{stop,kind}') IS DISTINCT FROM 'stopped'
             THEN 'the attempt has no confirmed stop'
           WHEN ah.state->'revoked'='true'::jsonb THEN 'the attempt authority was revoked'
           WHEN (ah.state->'revoked') IS DISTINCT FROM 'false'::jsonb
             THEN 'the authority record has no valid revocation state'
           WHEN ah.state->>'cancellation_id' IS NOT NULL
             THEN 'the attempt has a cancellation request'
         END
         FROM execution_attempts a JOIN profiled_authority_hot ah USING(attempt_id)
         WHERE a.attempt_id=$1",
    )
    .bind(id.attempt_id)
    .fetch_optional(&mut *db)
    .await?
    .unwrap_or_else(|| Some("the attempt or its authority record is missing".into()));
    if let Some(reason) = refusal {
        return Ok(Eligibility::Refused(reason));
    }
    let decision: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT decision,reason FROM delivery_decisions WHERE result_id=$1")
            .bind(id.report_id)
            .fetch_optional(&mut *db)
            .await?;
    match decision {
        None => Ok(Eligibility::Eligible(None)),
        Some((decision, reason)) if decision == "held" => Ok(Eligibility::Eligible(reason)),
        Some(_) => Ok(Eligibility::Refused(
            "the result already has a delivery decision".into(),
        )),
    }
}

pub fn answer(operation_id: Uuid, receipt: Value, replay: Value) -> Value {
    let replayed = receipt["operation_id"] != json!(operation_id);
    json!({"operation_id":operation_id,"verdict":"recorded","replayed_from":
        replayed.then(|| receipt["operation_id"].clone()),"receipt":receipt,"replay":replay,
        "next":"Delivery replays the verified merge and decides work.complete through its normal gates."})
}
