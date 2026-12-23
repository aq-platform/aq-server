//! Project/task fences for approval of publication and queue admission.
use crate::{
    DeliveryError,
    commands::{DeliveryTarget, GitTarget, onboarded_target},
    external_merge, retained_publication,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::PgConnection;
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Publish,
    Queue,
}
impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Publish => "publish",
            Self::Queue => "queue",
        }
    }
}

#[derive(Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct Revision {
    pub result_id: Option<Uuid>,
    pub pull_request: Option<i64>,
    pub published_head: Option<String>,
}

#[derive(Clone, Copy)]
pub struct Task {
    pub project: Uuid,
    pub task: Uuid,
}

/// Task aaa2b304: the task's newest result whose attempt no longer holds the
/// task, for example after `task.retry` released it. A delivery hold can still
/// name it, but it is not the current revision any more.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Retained {
    pub result_id: Uuid,
    pub attempt_id: Uuid,
    /// The attempt that holds the task now, if any (a newer offer).
    pub successor_attempt_id: Option<Uuid>,
    /// A newer attempt of the task has started (was granted).
    pub superseded: bool,
}

/// A closed PR can be reviewed against this receipt, never dispatched.
pub struct ExternalRevision {
    pub receipt: external_merge::Exact,
    pub identity: retained_publication::Identity,
    pub target: DeliveryTarget,
}

impl Task {
    /// Also held by the driver until the publication or merge step returns.
    /// Take before locking an attempt or a pull request.
    pub async fn lock(self, db: &mut PgConnection) -> sqlx::Result<()> {
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,0))")
            .bind(format!(
                "aq.delivery.admission/{}/{}",
                self.project, self.task
            ))
            .execute(db)
            .await?;
        Ok(())
    }

    /// Read the held attempt under the same lock the result writer uses.
    pub async fn revision(self, db: &mut PgConnection) -> sqlx::Result<Revision> {
        let attempt: Option<Uuid> = sqlx::query_scalar(
            "SELECT a.attempt_id FROM execution_attempts a JOIN profiled_launches l USING(attempt_id)
             WHERE a.task_id=$1 AND a.holds_task AND l.execution_spec#>>'{lifecycle,project_id}'=$2
             FOR UPDATE OF a",
        )
        .bind(self.task)
        .bind(self.project.to_string())
        .fetch_optional(&mut *db)
        .await?;
        let result_id: Option<Uuid> =
            sqlx::query_scalar("SELECT report_id FROM profiled_result_heads WHERE attempt_id=$1")
                .bind(attempt)
                .fetch_optional(&mut *db)
                .await?;
        let mut revision = Revision {
            result_id,
            ..Revision::default()
        };
        if let Some(result) = result_id {
            if let Some((number, head)) = self.published_revision(db, result).await? {
                revision.pull_request = Some(number);
                revision.published_head = Some(head);
            } else if let Some(merged) = self.external_revision(db, result, None).await? {
                revision.pull_request = Some(merged.receipt.pull_request);
                revision.published_head = Some(merged.identity.head);
            }
        }
        Ok(revision)
    }

    /// The newest result of the task when its attempt no longer holds the
    /// task ([`Retained`]). `None` while that attempt still holds it, when a
    /// newer attempt has a result of its own, or when the task has no result.
    pub async fn retained(self, db: &mut PgConnection) -> sqlx::Result<Option<Retained>> {
        let row: Option<(Uuid, Uuid, Option<Uuid>, bool)> = sqlx::query_as(
            "WITH latest AS (
               SELECT a.attempt_id,h.report_id,a.holds_task,
                 COALESCE((a.state#>>'{offer,binding,assignment_generation}')::bigint,
                   (a.state#>>'{offer,attempt,generation}')::bigint,0) AS generation
               FROM execution_attempts a JOIN profiled_result_heads h USING(attempt_id)
               JOIN profiled_launches l USING(attempt_id)
               WHERE a.task_id=$1 AND l.execution_spec#>>'{lifecycle,project_id}'=$2
               ORDER BY generation DESC, a.attempt_id DESC LIMIT 1)
             SELECT x.report_id,x.attempt_id,
               (SELECT b.attempt_id FROM execution_attempts b WHERE b.task_id=$1 AND b.holds_task),
               EXISTS(SELECT 1 FROM execution_attempts b LEFT JOIN profiled_authority_hot hot USING(attempt_id)
                 WHERE b.task_id=$1 AND b.attempt_id<>x.attempt_id
                   AND COALESCE((b.state#>>'{offer,binding,assignment_generation}')::bigint,
                     (b.state#>>'{offer,attempt,generation}')::bigint,0)>x.generation
                   AND NOT (COALESCE(hot.state,b.state)->>'status' IN ('offered','preparing','declined','never_granted')
                     AND COALESCE(jsonb_typeof(COALESCE(hot.state,b.state)->'grant'),'null')='null'))
             FROM latest x WHERE NOT x.holds_task",
        )
        .bind(self.task)
        .bind(self.project.to_string())
        .fetch_optional(db)
        .await?;
        Ok(row.map(
            |(result_id, attempt_id, successor_attempt_id, superseded)| Retained {
                result_id,
                attempt_id,
                successor_attempt_id,
                superseded,
            },
        ))
    }

    /// Use the exact external receipt for the held revision. A prior release
    /// already identifies its tuple even if the hold predates publication or
    /// an older merge operation still has a running host row. Each hold still
    /// needs its own approval for that tuple.
    pub async fn external_revision(
        self,
        db: &mut PgConnection,
        result: Uuid,
        waiting: Option<Uuid>,
    ) -> sqlx::Result<Option<ExternalRevision>> {
        self.receipt_revision(db, result, waiting, false).await
    }

    /// Task 44e974bc: the exact external receipt of the held result,
    /// whatever its holds' activations or older running merge rows say. Only
    /// an owner or supervisor release of a queue hold names this tuple; it
    /// approves nothing by itself and cannot retire a wait.
    pub async fn merged_revision(
        self,
        db: &mut PgConnection,
        result: Uuid,
    ) -> sqlx::Result<Option<ExternalRevision>> {
        self.receipt_revision(db, result, None, true).await
    }

    async fn receipt_revision(
        self,
        db: &mut PgConnection,
        result: Uuid,
        waiting: Option<Uuid>,
        any_hold: bool,
    ) -> sqlx::Result<Option<ExternalRevision>> {
        let row: Option<(String, Uuid)> = sqlx::query_as(
            "SELECT r.report_digest,g.repository_id FROM delivery_external_merges x
             JOIN delivery_merge_evidence m USING(operation_id)
             JOIN delivery_external_merge_replays q USING(operation_id)
             JOIN profiled_result_reports r ON r.report_id=x.report_id
             JOIN delivery_pull_requests p ON p.task_id=x.task_id
             JOIN delivery_git_grants g ON g.attempt_id=x.attempt_id
             JOIN project_execution_bindings b ON b.project_id=m.project_id
             WHERE b.deleted IS NULL AND b.paused IS NULL AND x.report_id=$1 AND x.task_id=$2 AND m.project_id=$3
               AND p.state='merged' AND p.number=m.pull_request AND p.checks_head=m.expected_head_sha
               AND ($5 OR
                 ($4::uuid IS NULL AND EXISTS (SELECT 1 FROM delivery_admission_holds h
                   JOIN delivery_admission_releases r USING(hold_id)
                   WHERE h.project_id=m.project_id AND h.task_id=x.task_id AND h.mode='queue'
                     AND r.result_id=x.report_id AND r.pull_request=m.pull_request
                     AND r.published_head=m.expected_head_sha))
                 OR (
                   (SELECT bool_and(h.activation=jsonb_build_object(
                        'result_id',x.report_id,'pull_request',m.pull_request,'published_head',m.expected_head_sha))
                    FROM delivery_admission_holds h
                    WHERE h.project_id=m.project_id AND h.task_id=x.task_id AND h.mode='queue')
                   AND NOT EXISTS (SELECT 1 FROM playbook_host_operations o
                       WHERE o.subject_id=$2::uuid::text AND o.command_name='pull_request.merge'
                         AND o.request#>>'{result_ready,result_id}'=$1::uuid::text
                         AND o.status='running' AND NOT o.request?'external_merge_replay'
                         AND o.operation_id IS DISTINCT FROM $4)
                 )
               )
             FOR SHARE OF b,p",
        )
        .bind(result).bind(self.task).bind(self.project).bind(waiting).bind(any_hold)
        .fetch_optional(&mut *db).await?;
        let Some((digest, repository_id)) = row else {
            return Ok(None);
        };
        let identity = match retained_publication::identity(
            &mut *db,
            self.project,
            result,
            &digest,
            repository_id,
        )
        .await
        {
            Ok(id) => id,
            Err(DeliveryError::Database(e)) => return Err(e),
            _ => return Ok(None),
        };
        let git = GitTarget {
            repository_id,
            binding_generation: identity.binding_generation,
        };
        let Some(target) = onboarded_target(&mut *db, self.project, git).await? else {
            return Ok(None);
        };
        match external_merge::exact(db, &identity, &target).await {
            Ok(Some(receipt)) => Ok(Some(ExternalRevision {
                receipt,
                identity,
                target,
            })),
            Err(DeliveryError::Database(e)) => Err(e),
            _ => Ok(None),
        }
    }

    pub async fn published_revision(
        self,
        db: &mut PgConnection,
        result: Uuid,
    ) -> sqlx::Result<Option<(i64, String)>> {
        // Only an observation or an open operation of this report can attach
        // the task's PR to it. A correction may reuse the same branch/number.
        sqlx::query_as(
            "SELECT p.number, COALESCE(r.merged_head, b.head) FROM delivery_pull_requests p
             JOIN LATERAL (
                 SELECT head FROM (
                     SELECT o.output->>'head' AS head, to_timestamp(o.completed_at_ms::double precision / 1000) AS at
                     FROM playbook_host_operations o
                     WHERE o.subject_id=$1::uuid::text AND o.command_name='branch.publish' AND o.status='published'
                       AND o.request->>'project'=$2 AND o.request#>>'{result_ready,result_id}'=$3
                       AND o.output->>'head' IS NOT NULL
                     UNION ALL
                     SELECT e.evidence#>>'{observation,head}', e.recorded_at
                     FROM retained_publication_recoveries e
                     WHERE e.report_id=$3::text::uuid
                       AND e.evidence#>>'{identity,task_id}'=$1::uuid::text
                       AND e.evidence#>>'{identity,project_id}'=$2
                       AND e.evidence#>>'{observation,state}'='published'
                 ) publications ORDER BY at DESC LIMIT 1
             ) b ON TRUE
             LEFT JOIN delivery_branch_refreshes r ON r.task_id=p.task_id AND r.project_id::text=$2
               AND r.result_head=b.head
             WHERE p.task_id=$1 AND p.state='open' AND b.head IS NOT NULL
               AND NOT EXISTS (SELECT 1 FROM delivery_external_merges WHERE report_id=$3::text::uuid)
               AND (EXISTS (
                   SELECT 1 FROM playbook_host_operations o
                   WHERE o.subject_id=$1::uuid::text AND o.request->>'project'=$2
                     AND o.request#>>'{result_ready,result_id}'=$3
                     AND ((o.command_name='pull_request.open' AND o.status='opened'
                             AND o.output->>'number'=p.number::text)
                       OR (o.command_name='pull_request.await_checks'
                             AND o.request->>'pull_request'=p.number::text
                             AND o.request#>>'{head_evidence,head}'=p.checks_head))
               ) OR EXISTS (
                   SELECT 1 FROM retained_pull_request_openings f
                   WHERE f.task_id=p.task_id AND f.report_id=$3::text::uuid
                     AND f.response->>'state'='opened' AND f.response->>'number'=p.number::text
                     AND f.response->>'head'=b.head
               ))",
        )
        .bind(self.task)
        .bind(self.project.to_string())
        .bind(result.to_string())
        .fetch_optional(db)
        .await
    }

    /// (Blocked, has a queue hold). The latter makes an approved merge
    /// single-dispatch even after all holds match its exact revision.
    pub async fn gate(
        self,
        db: &mut PgConnection,
        revision: &Revision,
        include_queue: bool,
    ) -> sqlx::Result<(bool, bool)> {
        sqlx::query_as(
            "SELECT COALESCE(bool_or(NOT EXISTS (
                SELECT 1 FROM delivery_admission_releases r
                WHERE r.hold_id=h.hold_id AND r.result_id=$3
                AND (h.mode='publish' OR (r.pull_request IS NOT DISTINCT FROM $4
                                         AND r.published_head IS NOT DISTINCT FROM $5))
             )), false), COALESCE(bool_or(h.mode='queue'), false)
             FROM delivery_admission_holds h
             WHERE h.project_id=$1 AND h.task_id=$2 AND ($6 OR h.mode='publish')",
        )
        .bind(self.project)
        .bind(self.task)
        .bind(revision.result_id)
        .bind(revision.pull_request)
        .bind(revision.published_head.as_deref())
        .bind(include_queue)
        .fetch_one(db)
        .await
    }

    pub async fn inspect(
        self,
        db: &mut PgConnection,
        revision: &Revision,
    ) -> sqlx::Result<Vec<Value>> {
        sqlx::query_scalar(
            "SELECT to_jsonb(h) || jsonb_build_object(
                'active', approval.operation_id IS NULL,
                'release', to_jsonb(approval),
                'current_revision', $6::jsonb
             )
             FROM delivery_admission_holds h
             LEFT JOIN LATERAL (
                 SELECT r.* FROM delivery_admission_releases r
                 WHERE r.hold_id=h.hold_id AND r.result_id=$3
                 AND (h.mode='publish' OR (r.pull_request IS NOT DISTINCT FROM $4
                                          AND r.published_head IS NOT DISTINCT FROM $5))
                 ORDER BY r.recorded_at_ms DESC, r.operation_id LIMIT 1
             ) approval ON TRUE
             WHERE h.project_id=$1 AND h.task_id=$2
             ORDER BY h.recorded_at_ms, h.hold_id",
        )
        .bind(self.project)
        .bind(self.task)
        .bind(revision.result_id)
        .bind(revision.pull_request)
        .bind(revision.published_head.as_deref())
        .bind(sqlx::types::Json(revision))
        .fetch_all(db)
        .await
    }
}

/// Records the start of a forge write after read-only preflight. An exact
/// queue approval can reserve only one dispatch across retries.
pub struct MergeDispatch {
    pub(crate) pool: sqlx::PgPool,
    pub(crate) operation: Uuid,
    pub(crate) now_ms: i64,
    pub(crate) approval: Option<QueueApproval>,
}

pub(crate) struct QueueApproval {
    pub(crate) task: Task,
    pub(crate) result: Uuid,
    pub(crate) pull_request: i64,
    pub(crate) head: String,
}
impl MergeDispatch {
    pub(crate) async fn reserve(&self) -> sqlx::Result<bool> {
        let mut tx = self.pool.begin().await?;
        if let Some(approval) = &self.approval {
            let inserted = sqlx::query(
                "INSERT INTO delivery_approved_merge_dispatches
                 (project_id,task_id,result_id,pull_request,published_head,operation_id)
                 VALUES($1,$2,$3,$4,$5,$6) ON CONFLICT DO NOTHING",
            )
            .bind(approval.task.project)
            .bind(approval.task.task)
            .bind(approval.result)
            .bind(approval.pull_request)
            .bind(&approval.head)
            .bind(self.operation)
            .execute(&mut *tx)
            .await?;
            if inserted.rows_affected() == 0 {
                return Ok(false);
            }
        }
        sqlx::query(
            "UPDATE playbook_host_operations
             SET request=request || jsonb_build_object('delivery_admission_started',$2::bigint)
             WHERE operation_id=$1 AND status='running' AND NOT request?'delivery_admission_started'",
        )
        .bind(self.operation)
        .bind(self.now_ms)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(true)
    }
}
