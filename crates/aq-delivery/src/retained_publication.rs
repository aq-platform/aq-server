//! Inspection and recovery of an exact retained result's publication. Observation
//! recovers a receipt without a new push; it may resume the current dispatch's own
//! pre-dispatch aq-git intent under its original operation ID ([`resume`]). The same
//! exact commit is sent again, under the same lease, only when its dispatch is proven
//! not to have landed or an operator authorized it (`result.publication.redispatch`).
//! Never releases source, accepts a result or changes a review gate.
use crate::{
    DeliveryError,
    commands::{
        CheckpointCandidate, Completion, Delivery, DeliveryTarget, FrozenCommand, Step,
        TaskOperation, task_branch,
    },
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool, Row};
use uuid::Uuid;
pub mod re_lease;
pub(crate) mod resume;
pub use resume::pre_dispatch_intent;
pub mod stale;
type Result<T> = std::result::Result<T, DeliveryError>;
pub const MERGE_IN_FLIGHT: &str = "merge_in_flight";
/// Where a running `branch.publish` keeps why its Git LFS upload failed.
pub const LFS_WAIT: &str = "lfs_publication_wait";
pub const MISSING_RESULT: &str = "exact retained result not found";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetainedCheckpoint {
    pub receipt_id: Uuid,
    pub retention_handle: Uuid,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Identity {
    pub project_id: Uuid,
    pub repository_id: Uuid,
    pub binding_generation: u64,
    pub task_id: Uuid,
    pub attempt_id: Uuid,
    pub report_id: Uuid,
    pub revision: String,
    pub head: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint: Option<RetainedCheckpoint>,
    /// Git submodules M9b: aq-git's trusted pin-update candidate whose head
    /// is the result's head. It was created from the retained transport
    /// source (which keeps the old pin) and is published as is; ordinary
    /// task-ref publication would carry the old pin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pin_candidate: Option<Uuid>,
}
impl Identity {
    /// This result's publication `operation`, for the merge queue check.
    pub(crate) fn queue_publication<'a>(
        &'a self,
        operation: Uuid,
        request: &'a Value,
        explicit: bool,
    ) -> crate::queue_lock::Publication<'a> {
        crate::queue_lock::Publication {
            operation,
            request,
            project: self.project_id,
            task: self.task_id,
            attempt: self.attempt_id,
            report: self.report_id,
            head: &self.head,
            explicit,
        }
    }
    pub(crate) fn candidate(&self) -> Option<CheckpointCandidate<'_>> {
        if let Some(id) = self.pin_candidate {
            return Some(CheckpointCandidate {
                id,
                head: &self.head,
            });
        }
        self.checkpoint.as_ref().map(|_| CheckpointCandidate {
            id: Uuid::new_v5(&self.report_id, b"aq.retained-publication.checkpoint.v1"),
            head: &self.head,
        })
    }

    pub(crate) async fn prepare_source(
        &self,
        delivery: &Delivery,
        target: &DeliveryTarget,
    ) -> std::result::Result<(), Step> {
        // A pin candidate is ready in aq-git already; `publish` re-proves its
        // child receipt and the old pin before any dispatch.
        if self.pin_candidate.is_some() {
            return Ok(());
        }
        if let Some((checkpoint, candidate)) = self.checkpoint.as_ref().zip(self.candidate()) {
            delivery
                .prepare_checkpoint(target, candidate, checkpoint.retention_handle)
                .await
                .map_err(|failure| match failure.code.as_str() {
                    "object_unavailable" => Step::Done(pre_dispatch_refusal("object_unavailable")),
                    "retention_not_found" => {
                        Step::Done(pre_dispatch_refusal("retention_not_found"))
                    }
                    _ => Step::Retry("prepare the retained checkpoint".into()),
                })?;
        }
        Ok(())
    }

    async fn inspect_publisher(
        &self,
        delivery: &Delivery,
        target: &DeliveryTarget,
        operation: Uuid,
        request: &Value,
    ) -> Value {
        delivery
            .inspect_publication_from(
                TaskOperation::new(operation, target, self.task_id),
                request["expected_old"].as_str(),
                &self.head,
                self.candidate(),
            )
            .await
    }

    pub fn matches(&self, request: &Value, subject: &str) -> bool {
        subject == self.task_id.to_string()
            && request["project"] == self.project_id.to_string()
            && request["task"] == self.task_id.to_string()
            && request["result_ready"]["project_id"] == self.project_id.to_string()
            && request["result_ready"]["task_id"] == self.task_id.to_string()
            && request["result_ready"]["attempt_id"] == self.attempt_id.to_string()
            && request["result_ready"]["result_id"] == self.report_id.to_string()
            && request["result_head"] == self.head
    }
    /// Whether `target` is where this result publishes: its repository at the
    /// binding generation it was admitted under, or at a later generation that
    /// only changed Home source approvals ([`crate::binding_refs`]).
    pub async fn accepts(
        &self,
        db: &mut PgConnection,
        target: &DeliveryTarget,
    ) -> sqlx::Result<bool> {
        Ok(target.git.repository_id == self.repository_id
            && crate::binding_refs::refs_only(
                db,
                self.repository_id,
                self.binding_generation,
                target.git.binding_generation,
            )
            .await?)
    }
    /// [`Self::accepts`], and the request's frozen publication target, if any,
    /// is still `target`.
    pub async fn matches_target(
        &self,
        db: &mut PgConnection,
        request: &Value,
        target: &DeliveryTarget,
    ) -> sqlx::Result<bool> {
        if !self.accepts(db, target).await? {
            return Ok(false);
        }
        match request.get("publication_target") {
            None => Ok(true),
            Some(frozen) => crate::binding_refs::same_target(db, frozen, target).await,
        }
    }
}
/// The admitted repository, report digest and centrally retained commit must all agree.
pub async fn identity(
    db: &mut PgConnection,
    project: Uuid,
    report: Uuid,
    revision: &str,
    repository: Uuid,
) -> Result<Identity> {
    let row = sqlx::query(
        "SELECT a.task_id,r.attempt_id,p.head,g.repository_id,p.source_receipt_id,s.artifact_id,
         (l.execution_spec#>>'{source,repository_binding_generation}')::bigint AS generation
         FROM profiled_result_reports r JOIN execution_attempts a USING(attempt_id)
         JOIN profiled_launches l USING(attempt_id)
         JOIN delivery_git_grants g USING(attempt_id)
         JOIN delivery_pushed_results p ON p.report_id=r.report_id AND p.attempt_id=r.attempt_id
         LEFT JOIN source_transfers s ON s.import_operation_id=p.source_receipt_id
         WHERE r.report_id=$1 AND r.report_digest=$2 AND g.repository_id=$3
         AND l.execution_spec#>>'{source,repository_id}'=$3::uuid::text
         AND l.execution_spec#>>'{lifecycle,project_id}'=$4::uuid::text
         AND p.head IS NOT NULL AND p.task_ref='refs/heads/aq/'||a.task_id::text",
    )
    .bind(report)
    .bind(revision)
    .bind(repository)
    .bind(project)
    .fetch_optional(&mut *db)
    .await?
    .ok_or(DeliveryError::InvalidInput(MISSING_RESULT))?;
    let checkpoint = row
        .get::<Option<Uuid>, _>("source_receipt_id")
        .map(|receipt_id| RetainedCheckpoint {
            receipt_id,
            retention_handle: row.get("artifact_id"),
        });
    let head: String = row.get("head");
    let pin_candidate = pin_candidate(db, report, &head).await?;
    Ok(Identity {
        project_id: project,
        repository_id: repository,
        binding_generation: u64::try_from(row.get::<i64, _>("generation"))
            .map_err(|_| DeliveryError::Protocol)?,
        task_id: row.get("task_id"),
        attempt_id: row.get("attempt_id"),
        report_id: report,
        revision: revision.into(),
        head,
        checkpoint,
        pin_candidate,
    })
}

/// Git submodules M9b: the pin candidate recorded as `report`'s head, if any.
async fn pin_candidate(db: &mut PgConnection, report: Uuid, head: &str) -> Result<Option<Uuid>> {
    let exists: bool =
        sqlx::query_scalar("SELECT to_regclass('submodule_pin_candidates') IS NOT NULL")
            .fetch_one(&mut *db)
            .await?;
    if !exists {
        return Ok(None);
    }
    Ok(sqlx::query_scalar(
        "SELECT candidate_id FROM submodule_pin_candidates WHERE report_id=$1 AND candidate_head=$2",
    )
    .bind(report)
    .bind(head)
    .fetch_optional(db)
    .await?)
}
/// Retains the pre-dispatch marker alongside a specific cause without changing
/// the playbook catalog's closed set of refusal reasons.
pub(crate) fn pre_dispatch_refusal(cause: &'static str) -> Completion {
    Completion {
        diagnostic: Some("publication_not_dispatched"),
        detail: Some(cause.into()),
        ..Completion::refused("unreachable")
    }
}

/// Only allowlisted host diagnostics become evidence and recovery instructions.
pub fn pre_dispatch_issue(note: &str) -> Option<(&'static str, &'static str, &'static str)> {
    let reupload = "Recover the exact checkpoint from the worker that has it and re-upload it to central AQ Git under the reporting attempt. Submit a corrected result with the new source receipt.";
    let review = "Ask the owner or authorized project supervisor to decide whether to request publication with result.publication.redispatch.";
    Some(match note.strip_prefix("publication_not_dispatched: ")? {
        "object_unavailable" => (
            "object_unavailable",
            "Central AQ Git is missing Git objects for the retained commit",
            reupload,
        ),
        "retention_not_found" => (
            "retention_not_found",
            "Central AQ Git is missing the retention handle for the retained commit",
            reupload,
        ),
        crate::result_guard::OWNER_DRAFT => (
            crate::result_guard::OWNER_DRAFT,
            "The task branch has an owner-controlled draft hold",
            review,
        ),
        crate::result_guard::ACTORLESS_LINEAGE => (
            crate::result_guard::ACTORLESS_LINEAGE,
            "The result's attempt lineage lacks a recorded owner or supervisor action",
            review,
        ),
        crate::queue_lock::PR_IN_MERGE_QUEUE => (
            crate::queue_lock::PR_IN_MERGE_QUEUE,
            "The task's pull request is in the merge queue at another head, and GitHub refuses pushes to a queued pull request's branch; the delivery hold's detail names the pull request and both heads",
            "AQ publishes by itself once the pull request leaves the merge queue. A supervisor can run pull_request.dequeue for it, or result.publication.redispatch for this result to let delivery dequeue the stale head and publish.",
        ),
        _ => return None,
    })
}

/// Only structured, bounded diagnostics leave the publisher. No raw stderr or credentials.
fn summary(id: Uuid, status: &str, request: &Value, output: &Value) -> Value {
    fn oid(value: &Value) -> Option<&str> {
        value
            .as_str()
            .filter(|s| s.len() == 40 && crate::commands::object_id(s))
    }
    let status =
        matches!(status, "running" | "published" | "conflict" | "refused").then_some(status);
    let note = request["answer_note"].as_str();
    let pre_dispatch = note
        .and_then(pre_dispatch_issue)
        .filter(|_| status == Some("refused"));
    let diagnostic = note
        .map(|note| {
            if pre_dispatch.is_some() {
                "publication_not_dispatched"
            } else {
                note
            }
        })
        .filter(|s| {
            matches!(
                *s,
                "remote_rejected"
                    | "rejected"
                    | "git_transport"
                    | "git_protocol"
                    | "git_error"
                    | "reconciliation_required"
                    | "publication_not_dispatched"
                    | "publication_indeterminate"
                    | crate::external_merge::PUBLICATION_REPLAY
            )
        });
    let reason = output["reason"]
        .as_str()
        .filter(|s| matches!(*s, "no_branch" | "no_access" | "unreachable"));
    // Task 36719f1d: the bounded class delivery recorded for a refused push.
    let rejection_class = request["rejection_class"]
        .as_str()
        .filter(|_| status == Some("refused"))
        .map(crate::commands::rejection_class);
    let mut summary = json!({"operation_id":id,"status":status,"expected_old":oid(&request["expected_old"]),
        "head":oid(&request["result_head"]),"diagnostic":diagnostic,
        "reason":reason,"rejection_class":rejection_class,
        "rejection_detail":"Raw remote rejection text is not exposed by this host; do not infer a permission change from this diagnostic."});
    if let Some((code, cause, action)) = pre_dispatch {
        summary["blocking_reason"] = json!(code);
        summary["cause"] = json!(cause);
        summary["required_action"] = json!(action);
    }
    summary
}

fn pre_dispatch_publisher(publication: &Value) -> Option<Value> {
    publication["blocking_reason"].as_str()?;
    Some(json!({"state":"not_dispatched","operation_id":publication["operation_id"]}))
}
/// Immutable evidence that the queued first publication was superseded. A
/// possible outgoing push, including one made before dispatch journaling,
/// keeps its original fence.
pub async fn superseded_first(
    db: &mut PgConnection,
    report: Uuid,
) -> sqlx::Result<Option<(Uuid, Uuid)>> {
    let proof = sqlx::query_as(
        "SELECT q.operation_id,x.operation_id FROM retained_publication_redispatch_requests q
         JOIN delivery_external_merges x USING(report_id)
         WHERE q.report_id=$1 AND q.publication_operation_id IS NULL
         AND q.request->'identity'=x.receipt->'identity'",
    )
    .bind(report)
    .fetch_optional(&mut *db)
    .await?;
    if proof.is_some() && dispatched(&mut *db, Uuid::nil(), report).await? {
        return Ok(None);
    }
    Ok(proof)
}

/// A first publication that `result.publication.redispatch` queued and no
/// dispatch has carried yet.
#[derive(Debug, Clone, PartialEq)]
pub struct QueuedFirst {
    /// The redispatch request's operation ID.
    pub operation: Uuid,
    /// Why no `aq.work.result_ready` announcement can carry it now; `None`
    /// while the next announcement still can.
    pub refusal: Option<QueuedRefusal>,
}

/// The typed reason a queued first publication is settled as refused instead
/// of staying queued with no publication operation (task
/// 0890c907-cb15-4970-91bc-20261210e734).
#[derive(Debug, Clone, PartialEq)]
pub struct QueuedRefusal {
    /// [`QUEUED_REFUSED_BEFORE_DISPATCH`], [`QUEUED_DELIVERY_DECISION`] or
    /// [`QUEUED_ATTEMPT_RELEASED`].
    pub reason: &'static str,
    /// The refused publication operation and its reason, or the delivery
    /// decision; `null` for a released attempt.
    pub detail: Value,
}

/// The latest publication of the result since the request was refused before
/// it reached aq-git (for example `unreachable`). A later announcement may still
/// carry the request; until then it is not queued.
pub const QUEUED_REFUSED_BEFORE_DISPATCH: &str = "refused_before_dispatch";
/// Delivery recorded a decision on the result since the request, so the result
/// is no longer announced.
pub const QUEUED_DELIVERY_DECISION: &str = "delivery_decision";
/// The result's attempt no longer holds the task, so the result is no longer announced.
pub const QUEUED_ATTEMPT_RELEASED: &str = "attempt_released";

/// The first publication queued for `report` that no dispatch carried yet, if
/// any, and why it can no longer be carried. Only an announcement of a pending
/// result carries such a request: one whose attempt holds the task and that has
/// no delivery decision (`aq_playbook_domain::delivery_store`). An outside merge
/// supersedes the request instead ([`superseded_first`]), and a request the
/// published exact commit made stale is resolved ([`stale`]).
pub async fn queued_first(
    db: &mut PgConnection,
    report: Uuid,
) -> sqlx::Result<Option<QueuedFirst>> {
    let row: Option<(Uuid, bool, Option<Value>, Option<Value>)> = sqlx::query_as(
        "SELECT q.operation_id,
           EXISTS(SELECT 1 FROM profiled_result_reports r JOIN execution_attempts a USING(attempt_id)
                  WHERE r.report_id=q.report_id AND a.holds_task),
           (SELECT jsonb_build_object('decision',d.decision,'reason',d.reason,'decided_at_ms',d.decided_at_ms)
              FROM delivery_decisions d WHERE d.result_id=q.report_id),
           (SELECT jsonb_build_object('operation_id',o.operation_id,'reason',o.output->'reason')
              FROM (SELECT p.operation_id,p.status,p.request,p.output FROM playbook_host_operations p
                    WHERE p.command_name='branch.publish'
                      AND p.request#>>'{result_ready,result_id}'=q.report_id::text
                      AND p.created_at_ms>=(extract(epoch FROM q.created_at)*1000)::bigint
                    ORDER BY p.created_at_ms DESC,p.operation_id DESC LIMIT 1) o
              WHERE o.status='refused' AND split_part(o.request->>'answer_note', ':', 1)='publication_not_dispatched')
         FROM retained_publication_redispatch_requests q
         WHERE q.report_id=$1 AND q.publication_operation_id IS NULL
           AND NOT EXISTS(SELECT 1 FROM retained_publication_dispatches d WHERE d.report_id=q.report_id)
           AND NOT EXISTS(SELECT 1 FROM delivery_external_merges x WHERE x.report_id=q.report_id)
           AND NOT EXISTS(SELECT 1 FROM retained_publication_stale_markers s WHERE s.marker_id=q.operation_id)",
    )
    .bind(report)
    .fetch_optional(db)
    .await?;
    Ok(row.map(|(operation, claimed, decision, refused)| {
        let refusal = match (refused, decision) {
            (Some(detail), _) => Some((QUEUED_REFUSED_BEFORE_DISPATCH, detail)),
            (None, Some(detail)) => Some((QUEUED_DELIVERY_DECISION, detail)),
            (None, None) if !claimed => Some((QUEUED_ATTEMPT_RELEASED, Value::Null)),
            (None, None) => None,
        };
        QueuedFirst {
            operation,
            refusal: refusal.map(|(reason, detail)| QueuedRefusal { reason, detail }),
        }
    }))
}

pub async fn lock_publication(db: &mut PgConnection, report: Uuid) -> sqlx::Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,179))")
        .bind(report.to_string())
        .execute(db)
        .await?;
    Ok(())
}

/// A queued or authorized dispatch not yet sent, or a publication command of
/// this result still running.
pub async fn in_flight(
    db: &mut PgConnection,
    report: Uuid,
    superseded: Option<Uuid>,
) -> sqlx::Result<bool> {
    Ok(in_flight_operation(db, report, superseded).await?.is_some())
}

/// Every marker that can hold the publication fence of result `$1` (`$2`: an
/// unissued first retry an exact external merge superseded). Each is the ID of a
/// running delivery operation of the result, of a publication request no dispatch
/// consumed yet, or of a dispatch kept visible against an external merge.
///
/// Filter before checking merge evidence. Otherwise PostgreSQL estimates
/// the cost of that check across the entire history and can trigger JIT
/// compilation while holding the attempt lock, even with no running rows.
/// [`active_markers`] is this query with its `{same_target}` predicate.
const ACTIVE_MARKERS: &str = "WITH running AS MATERIALIZED (
           SELECT o.operation_id,o.command_name,o.subject_id,o.request FROM playbook_host_operations o
           WHERE o.request#>>'{result_ready,result_id}'=$1::text AND o.status='running'
           AND (o.command_name IN ('branch.publish','branch.renumber_migrations')
                OR o.command_name LIKE 'pull_request.%')
         )
         SELECT o.operation_id FROM running o
           WHERE NOT (o.command_name='pull_request.merge' AND EXISTS (
               SELECT 1 FROM delivery_merge_evidence m
               LEFT JOIN delivery_external_merges x USING(operation_id)
               WHERE m.operation_id IN (o.operation_id,
                   (SELECT operation_id FROM delivery_external_merges WHERE report_id=$1))
                 AND m.result_id=$1 AND m.task_id::text=o.subject_id
                 AND ((x.operation_id IS NULL AND m.operation_id=o.operation_id) OR (
                     x.report_id=m.result_id AND m.task_id=x.task_id
                     AND m.project_id::text=o.request#>>'{result_ready,project_id}'
                     AND m.attempt_id=x.attempt_id AND m.attempt_id::text=o.request#>>'{result_ready,attempt_id}'
                     AND {same_target}
                     AND m.pull_request::text=o.request->>'pull_request'
                     AND m.expected_head_sha=o.request->>'expected_head_sha'
                     AND x.receipt#>>'{merged,pull_request_head}'=
                         COALESCE(o.request->>'pull_request_head',m.expected_head_sha)
                 ))
                 AND NOT EXISTS (SELECT 1 FROM delivery_admission_active_holds h
                     WHERE h.project_id=m.project_id AND h.task_id=m.task_id
                       AND NOT EXISTS (SELECT 1 FROM delivery_admission_releases r
                           WHERE r.hold_id=h.hold_id AND r.result_id=m.result_id
                             AND (h.mode='publish' OR (r.pull_request=m.pull_request
                                 AND r.published_head=COALESCE(o.request->>'pull_request_head',m.expected_head_sha)))))
           ))
         UNION ALL
         SELECT q.operation_id FROM retained_publication_redispatch_requests q WHERE q.report_id=$1 AND q.operation_id IS DISTINCT FROM $2
           AND NOT EXISTS(SELECT 1 FROM retained_publication_redispatches d
                          WHERE d.authorization_id=q.operation_id)
           AND (q.publication_operation_id IS NOT NULL OR NOT EXISTS(
                SELECT 1 FROM retained_publication_dispatches p WHERE p.report_id=q.report_id))
         UNION ALL
         SELECT p.operation_id FROM retained_publication_dispatches p
           JOIN retained_publication_redispatch_requests q USING(report_id)
           JOIN delivery_external_merges x USING(report_id)
           WHERE p.report_id=$1 AND q.publication_operation_id IS NULL
             AND q.request->'identity'=x.receipt->'identity'";

fn active_markers() -> String {
    let same = crate::binding_refs::same_target_sql("o.request->'merge_target'", "m.target");
    ACTIVE_MARKERS.replace("{same_target}", &same)
}

/// The operation holding publication authority, used to identify the recovery blocker.
/// A dispatch can consume the queued first request before its Git answer is known.
/// Keep that dispatch visible when evaluating retirement against an external merge.
/// A merge can leave its host row running after the forge effect is proven.
/// Preserve any outstanding admission approval before clearing that blocker.
/// A marker the exact published commit makes stale ([`stale`]) is resolved
/// first, with its audit record, and no longer holds the fence.
pub async fn in_flight_operation(
    db: &mut PgConnection,
    report: Uuid,
    superseded: Option<Uuid>,
) -> sqlx::Result<Option<Uuid>> {
    stale::resolve(&mut *db, report).await?;
    sqlx::query_scalar(&format!(
        "SELECT operation_id FROM ({}) active
         WHERE NOT EXISTS(SELECT 1 FROM retained_publication_stale_markers s
                          WHERE s.marker_id=active.operation_id AND s.report_id=$1)
         ORDER BY operation_id LIMIT 1",
        active_markers()
    ))
    .bind(report)
    .bind(superseded)
    .fetch_optional(db)
    .await
}

/// Diagnostic only: preserve the in-flight fence while naming merge operations accurately.
pub async fn in_flight_reason(db: &mut PgConnection, operation: Uuid) -> sqlx::Result<String> {
    let merge: Option<Option<String>> = sqlx::query_scalar(
        "SELECT request->>'pull_request' FROM playbook_host_operations
         WHERE operation_id=$1 AND command_name='pull_request.merge'",
    )
    .bind(operation)
    .fetch_optional(db)
    .await?;
    Ok(match merge {
        Some(pr) => format!(
            "{MERGE_IN_FLIGHT}: {operation}; PR #{}",
            pr.as_deref().unwrap_or("unknown")
        ),
        None => format!("publication_in_flight: {operation}"),
    })
}

/// UUID keyset pagination preserves access to all original and subsequent identities.
pub async fn inspect(pool: &PgPool, identity: &Identity, after: Option<Uuid>) -> Result<Value> {
    let rows = sqlx::query(
        "SELECT operation_id,subject_id,status,request,output FROM playbook_host_operations
        WHERE command_name='branch.publish' AND request#>>'{result_ready,result_id}'=$1
        AND subject_id=$3 AND request->>'task'=$3 AND request#>>'{result_ready,task_id}'=$3
        AND request->>'project'=$4 AND request#>>'{result_ready,project_id}'=$4
        AND request#>>'{result_ready,attempt_id}'=$5 AND request->>'result_head'=$6
        AND ($2::uuid IS NULL OR operation_id>$2) ORDER BY operation_id LIMIT 26",
    )
    .bind(identity.report_id.to_string())
    .bind(after)
    .bind(identity.task_id.to_string())
    .bind(identity.project_id.to_string())
    .bind(identity.attempt_id.to_string())
    .bind(&identity.head)
    .fetch_all(pool)
    .await?;
    let more = rows.len() > 25;
    let mut operations = Vec::new();
    let mut cursor = None;
    for row in rows.into_iter().take(25) {
        let request: Value = row.get("request");
        let id: Uuid = row.get("operation_id");
        cursor = Some(id);
        if identity.matches(&request, row.get("subject_id")) {
            operations.push(summary(
                id,
                row.get("status"),
                &request,
                &row.get::<Option<Value>, _>("output").unwrap_or(Value::Null),
            ));
        }
    }
    // Each `result.publication.redispatch` of the result and the publication
    // operation that carried it out: the first dispatch for a queued first
    // publication, the operator's re-dispatch for an authorized one.
    let requests: Vec<(Uuid, Option<Uuid>, Option<Uuid>, Value)> = sqlx::query_as(
        "SELECT q.operation_id,q.publication_operation_id,
           COALESCE((SELECT r.operation_id FROM retained_publication_redispatches r
                     WHERE r.authorization_id=q.operation_id),
                    CASE WHEN q.publication_operation_id IS NULL THEN d.operation_id END),
           q.request->'state'
         FROM retained_publication_redispatch_requests q
         LEFT JOIN retained_publication_dispatches d ON d.report_id=q.report_id
         WHERE q.report_id=$1 ORDER BY q.created_at,q.operation_id LIMIT 25",
    )
    .bind(identity.report_id)
    .fetch_all(pool)
    .await?;
    let mut conn = pool.acquire().await?;
    let superseded = superseded_first(&mut conn, identity.report_id).await?;
    let correction = crate::reviewed_revision::receipt(&mut conn, identity.report_id).await?;
    // A queued first publication that no announcement can carry any more is
    // shown refused with its typed reason, never queued with no operation.
    let queued = queued_first(&mut conn, identity.report_id).await?;
    let redispatches: Vec<Value> = requests
        .into_iter()
        .map(|(operation, fence, dispatched, requested)| {
            let merged = superseded.filter(|(retry, _)| *retry == operation);
            let reviewed = correction
                .as_ref()
                .filter(|r| r["superseded_first_publication"] == json!(operation));
            let refusal = queued
                .as_ref()
                .filter(|q| q.operation == operation && dispatched.is_none())
                .and_then(|q| q.refusal.as_ref());
            let state = if dispatched.is_some() {
                json!("dispatched")
            } else if merged.is_some() {
                json!("superseded_by_external_merge")
            } else if reviewed.is_some() {
                json!("superseded_by_reviewed_revision")
            } else if refusal.is_some() {
                json!("refused")
            } else {
                requested.clone()
            };
            let mut row = json!({"operation_id":operation,"requested":requested,"state":state,
                "fence_operation_id":fence,"publication_operation_id":dispatched});
            if let Some((_, merge)) = merged {
                row["merge_operation_id"] = json!(merge);
            }
            if let Some(review) = reviewed {
                row["review_operation_id"] = review["operation_id"].clone();
            } else if let Some(refusal) = refusal.filter(|_| merged.is_none()) {
                row["refusal_reason"] = json!(refusal.reason);
                row["refusal_detail"] = refusal.detail.clone();
            }
            row
        })
        .collect();
    // Project the decision and the current result-ready event in one read.
    // The decision keeps the refusal code after the outbox receipt is pruned.
    let (decision, host_refusal, waiting): (Option<Value>, Option<Value>, Option<Value>) = sqlx::query_as(
        "SELECT CASE WHEN d.decision IS NOT NULL
                  THEN jsonb_build_object('decision',d.decision,'reason',d.reason,'decided_at_ms',d.decided_at_ms) END,
                COALESCE(o.engine_receipt->'publication_refusal',
                  CASE WHEN d.reason=$3 AND d.reannounced_refusal IS NOT NULL
                  THEN jsonb_build_object('class','permanent','code',d.reannounced_refusal) END),
                CASE WHEN o.status='pending' OR (o.status='engine_accepted' AND NOT o.fanout_complete)
                  THEN jsonb_build_object('event_id',o.event_id,'status',o.status,'created_at_ms',o.created_at_ms) END
         FROM (SELECT $1::uuid AS report,$2::uuid AS task) r
         LEFT JOIN delivery_decisions d ON d.result_id=r.report AND d.task_id=r.task
         LEFT JOIN delivery_tasks t ON t.task_id=r.task AND t.emitted_result_id=r.report
         LEFT JOIN playbook_outbox o ON o.event_id=t.emitted_event_id AND o.producer='aq.host.bridge@1'",
    )
    .bind(identity.report_id)
    .bind(identity.task_id)
    .bind(HOST_REFUSAL_HOLD)
    .fetch_one(&mut *conn)
    .await?;
    let with_host_state = |mut response: Value| {
        response["host_refusal"] = host_refusal.unwrap_or(Value::Null);
        response["waiting_events"] = Value::Array(waiting.into_iter().collect());
        Ok(response)
    };
    with_host_state(
        json!({"identity":identity,"operations":operations,"redispatches":redispatches,"delivery_decision":decision,"next_after":more.then_some(cursor).flatten(),
        "recovery":"result.publication.reconcile binds the original aq-git journal and reconciles only pending dispatched or indeterminate records under its frozen generation. When that journal proves nothing, it reads the current dispatch's journal: an applied receipt there is consumed, and a pre-dispatch intent of the exact request is resumed under its own operation ID once every other publication of the result has no journal or was rejected. A forge branch containing the exact retained result also proves publication. A proven publication lifts a publication_stuck hold. It never pushes a new operation. The host can retry a dispatch when its journal is terminal and the forge branch still equals the lease. An owner or an authorized supervisor can use result.publication.redispatch to queue first publication when there is no dispatch, or authorize one more push of the same exact commit under its recorded lease. A publication refused before dispatch (diagnostic publication_not_dispatched) never reached aq-git. When the task's recorded pull request is merged or closed at another head, the next accepted publication retires it: it leases on the forge branch's current head, and pull_request.open opens a new pull request for the same branch. Repeated identical refusals before dispatch hold the result as publication_refused, and result.publication.redispatch lifts that hold and queues the publication again. A queued first publication keeps its attempt's claim until an announcement carries it; one that no announcement can carry any more is listed as refused, with refusal_reason refused_before_dispatch, delivery_decision or attempt_released. No force, worker replacement or claim release is authorized."}),
    )
}
/// Validate the immutable result/repository before any publication-related read.
pub async fn validate_target(
    pool: &PgPool,
    frozen: FrozenCommand<'_>,
    target: &DeliveryTarget,
) -> Result<Identity> {
    let report = frozen.request["result_ready"]["result_id"]
        .as_str()
        .and_then(|s| s.parse::<Uuid>().ok())
        .ok_or(DeliveryError::InvalidInput(
            "publication requires exact result",
        ))?;
    let project = frozen.request["project"]
        .as_str()
        .and_then(|s| s.parse().ok())
        .ok_or(DeliveryError::InvalidInput("project"))?;
    let revision: String =
        sqlx::query_scalar("SELECT report_digest FROM profiled_result_reports WHERE report_id=$1")
            .bind(report)
            .fetch_one(pool)
            .await?;
    let mut db = pool.acquire().await?;
    let admitted = identity(
        &mut db,
        project,
        report,
        &revision,
        target.git.repository_id,
    )
    .await?;
    if !admitted.matches(frozen.request, &admitted.task_id.to_string())
        || !admitted
            .matches_target(&mut db, frozen.request, target)
            .await?
    {
        return Err(DeliveryError::InvalidInput(
            "publication identity or repository binding differs",
        ));
    }
    Ok(admitted)
}
/// Historical requests and committed dispatches both forbid another push. A host
/// answer replayed from an external merge is a read, even though it says `published`.
/// Another publication still running is not historical: it reaches Git only
/// through the dispatch [`reserve`] commits first, which the first clause sees.
/// Two running publications of one result therefore settle on one dispatch, and
/// the other recovers its receipt (task d4894acd), instead of each fencing the
/// other forever.
pub async fn dispatched(
    db: impl sqlx::PgExecutor<'_>,
    operation: Uuid,
    report: Uuid,
) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM retained_publication_dispatches WHERE report_id=$2)
        OR EXISTS(SELECT 1 FROM playbook_host_operations WHERE command_name='branch.publish'
        AND operation_id<>$1 AND request#>>'{result_ready,result_id}'=$2::uuid::text
        AND status<>'running'
        AND NOT ((status='refused' AND split_part(request->>'answer_note', ':', 1) IS NOT DISTINCT FROM 'publication_not_dispatched')
              OR (status='published' AND request->>'answer_note' IS NOT DISTINCT FROM $3)))",
    )
    .bind(operation)
    .bind(report)
    .bind(crate::external_merge::PUBLICATION_REPLAY)
    .fetch_one(db)
    .await
}
/// Freeze the dispatch immediately before calling Git, after read-only preflight.
/// A new UUID cannot evade an original dispatch or a historical attempt.
pub async fn reserve(
    pool: &PgPool,
    frozen: FrozenCommand<'_>,
    target: &DeliveryTarget,
) -> Result<bool> {
    let id = validate_target(pool, frozen, target).await?;
    let report = id.report_id;
    let mut tx = pool.begin().await?;
    lock_publication(&mut tx, report).await?;
    let origin = (id.project_id, id.task_id, id.attempt_id, report);
    if crate::reviewed_revision::receipt(&mut tx, report)
        .await?
        .is_some()
        || crate::external_merge::replay(&mut tx, origin, target)
            .await?
            .is_some()
    {
        return Ok(false);
    }
    let prior = dispatched(&mut *tx, frozen.operation, report).await?;
    let inserted = if prior {
        false
    } else {
        sqlx::query("INSERT INTO retained_publication_dispatches(report_id,operation_id,request,target) VALUES($1,$2,$3,$4) ON CONFLICT DO NOTHING")
            .bind(report).bind(frozen.operation).bind(frozen.request).bind(serde_json::to_value(target)?)
            .execute(&mut *tx).await?.rows_affected() == 1
    };
    tx.commit().await?;
    Ok(inserted)
}
/// Repeated request IDs replay the immutable observation. A new ID may observe again.
pub async fn reconcile(
    pool: &PgPool,
    delivery: &Delivery,
    target: &DeliveryTarget,
    identity: &Identity,
    operation: Uuid,
    original: Uuid,
    actor: Uuid,
) -> Result<Value> {
    loop {
        let mut tx = pool.begin().await?;
        let observation = observe(
            RequestWriter::Current,
            &mut tx,
            delivery,
            target,
            identity,
            operation,
            original,
            actor,
        )
        .await?;
        tx.commit().await?;
        if let Observation::Finished(evidence) = observation {
            return Ok(evidence);
        }
        // The request is now durable. Reacquire and recheck eligibility before resuming it.
    }
}

enum Observation {
    RequestPrepared,
    Finished(Value),
}

enum RequestWriter<'a> {
    Current,
    // Playbook steps own their outer transaction and require an independent durable write.
    Independent(&'a PgPool),
}

/// `reconcile` in the caller's transaction `db`, which may already hold the attempt lock.
#[allow(clippy::too_many_arguments)]
async fn observe(
    writer: RequestWriter<'_>,
    db: &mut PgConnection,
    delivery: &Delivery,
    target: &DeliveryTarget,
    identity: &Identity,
    operation: Uuid,
    original: Uuid,
    actor: Uuid,
) -> Result<Observation> {
    let recorded = self::identity(
        &mut *db,
        identity.project_id,
        identity.report_id,
        &identity.revision,
        identity.repository_id,
    )
    .await?;
    if recorded != *identity {
        return Err(DeliveryError::InvalidInput("retained identity differs"));
    }
    if operation.is_nil() || operation == original {
        return Err(DeliveryError::InvalidInput(
            "recovery needs its own operation ID",
        ));
    }
    let request = json!({"identity":identity,"target":target,"publication_operation_id":original,"actor_id":actor});
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,179))")
        .bind(operation.to_string())
        .execute(&mut *db)
        .await?;
    if let Some(row) = sqlx::query(
        "SELECT request,evidence FROM retained_publication_recoveries WHERE operation_id=$1",
    )
    .bind(operation)
    .fetch_optional(&mut *db)
    .await?
    {
        if row.get::<Value, _>("request") != request {
            return Err(DeliveryError::IdempotencyConflict);
        }
        return Ok(Observation::Finished(row.get("evidence")));
    }
    let eligible: Option<bool> = sqlx::query_scalar(
        "SELECT a.holds_task AND h.report_id=$2
         AND ah.state#>>'{stop,kind}'='stopped' AND ah.state->'revoked'='false'::jsonb
         AND ah.state->>'cancellation_id' IS NULL
         FROM execution_attempts a JOIN profiled_result_heads h USING(attempt_id)
         JOIN profiled_authority_hot ah USING(attempt_id) WHERE a.attempt_id=$1 FOR UPDATE OF a,h",
    )
    .bind(identity.attempt_id)
    .bind(identity.report_id)
    .fetch_optional(&mut *db)
    .await?;
    if eligible != Some(true) {
        return Err(DeliveryError::InvalidInput(
            "result is no longer held and eligible",
        ));
    }
    let row = sqlx::query("SELECT command_name,request,subject_id,status,output FROM playbook_host_operations WHERE operation_id=$1")
        .bind(original).fetch_optional(&mut *db).await?.ok_or(DeliveryError::InvalidInput("publication not found"))?;
    let operation_kind: String = row.get("command_name");
    if operation_kind != "branch.publish" {
        return Err(DeliveryError::NotAPublicationOperation { operation_kind });
    }
    let frozen: Value = row.get("request");
    if !identity.matches(&frozen, row.get("subject_id"))
        || !identity.matches_target(&mut *db, &frozen, target).await?
    {
        return Err(DeliveryError::InvalidInput(
            "publication identity or repository binding differs",
        ));
    }
    let publication = summary(
        original,
        row.get("status"),
        &frozen,
        &row.get::<Option<Value>, _>("output").unwrap_or(Value::Null),
    );
    // The outer operation lock serializes callers. Persist this request in its
    // own transaction before the journal-changing reconciliation, even if this
    // transaction later loses its receipt or the process stops.
    let journal = if let Some(row) = sqlx::query("SELECT request,publisher FROM retained_publication_recovery_requests WHERE operation_id=$1")
        .bind(operation).fetch_optional(&mut *db).await? {
        if row.get::<Value,_>("request") != request { return Err(DeliveryError::IdempotencyConflict); }
        row.get("publisher")
    } else {
        let journal = match pre_dispatch_publisher(&publication) {
            Some(evidence) => evidence,
            None => identity.inspect_publisher(delivery, target, original, &frozen).await,
        };
        let insert = sqlx::query("INSERT INTO retained_publication_recovery_requests(operation_id,publication_operation_id,report_id,request,publisher) VALUES($1,$2,$3,$4,$5)")
            .bind(operation).bind(original).bind(identity.report_id).bind(&request).bind(&journal);
        match writer {
            RequestWriter::Current => {
                insert.execute(&mut *db).await?;
                return Ok(Observation::RequestPrepared);
            }
            RequestWriter::Independent(pool) => {
                insert.execute(pool).await?;
            }
        }
        journal
    };
    // A selected journal that proves nothing defers to the current dispatch:
    // its applied receipt, or that receipt after resuming its exact pre-dispatch intent.
    let dispatch =
        resume::bound_dispatch(db, delivery, target, identity, (original, &journal)).await?;
    let observation = match &dispatch {
        Some(bound) => {
            let fence = bound["operation_id"]
                .as_str()
                .and_then(|id| id.parse().ok())
                .ok_or(DeliveryError::Protocol)?;
            delivery
                .reconcile_publication(target, operation, fence, &identity.head, &bound["journal"])
                .await
        }
        None if journal["state"] == "not_dispatched"
            && !dispatched(&mut *db, original, identity.report_id).await? =>
        {
            json!({"state":"held","reason":publication["blocking_reason"],
                "required_action":publication["required_action"]})
        }
        None => {
            delivery
                .reconcile_publication(target, operation, original, &identity.head, &journal)
                .await
        }
    };
    let observation = settle(db, delivery, target, identity, observation).await?;
    // A proven publication of the exact commit lets ordinary delivery go on.
    let hold_cleared = observation["state"] == "published"
        && observation["head"] == json!(identity.head)
        && clear_publication_hold(db, identity).await?;
    let evidence = json!({"operation_id":operation,"publication":publication,
        "identity":identity,"target_ref":task_branch(identity.task_id),
        "publisher":journal,"dispatch":dispatch,"hold_cleared":hold_cleared,
        "observation":observation});
    sqlx::query("INSERT INTO retained_publication_recoveries(operation_id,publication_operation_id,report_id,request,evidence) VALUES($1,$2,$3,$4,$5)")
        .bind(operation).bind(original).bind(identity.report_id).bind(request).bind(&evidence).execute(&mut *db).await?;
    Ok(Observation::Finished(evidence))
}
/// Lift the `publication_stuck` hold of the exact result, if it has one.
async fn clear_publication_hold(db: &mut PgConnection, identity: &Identity) -> Result<bool> {
    Ok(sqlx::query(
        "DELETE FROM delivery_decisions WHERE result_id=$1 AND task_id=$2 AND decision='held' AND reason=$3",
    )
    .bind(identity.report_id)
    .bind(identity.task_id)
    .bind(PUBLICATION_HOLD)
    .execute(db)
    .await?
    .rows_affected()
        > 0)
}
/// An observation the publisher journal could not prove (unavailable, refused, held)
/// still settles as published when the exact result commit is already proven: by a
/// receipt AQ holds (the evidence `result.publication.redispatch` refuses as
/// "already published"), or by the forge's task branch being at exactly that commit
/// (a push that landed while its client saw a transport failure). A read; never pushes.
async fn settle(
    db: &mut PgConnection,
    delivery: &Delivery,
    target: &DeliveryTarget,
    identity: &Identity,
    observation: Value,
) -> Result<Value> {
    if observation["state"] == "published" {
        return Ok(observation);
    }
    let Some(mut proof) = publication_proof(db, delivery, target, identity).await? else {
        return Ok(observation);
    };
    proof["journal_observation"] = observation;
    Ok(proof)
}
async fn publication_proof(
    db: &mut PgConnection,
    delivery: &Delivery,
    target: &DeliveryTarget,
    identity: &Identity,
) -> Result<Option<Value>> {
    if exact_published(db, identity.report_id, &identity.head).await? {
        return Ok(Some(json!({"state":"published","head":identity.head,
            "caused_by_this_operation":false,"receipt":"aq_receipt"})));
    }
    let mut proof = delivery
        .observe_publication(target, identity.task_id, &identity.head)
        .await;
    if let Some(value) = &mut proof
        && value["observed_head"] == identity.head
    {
        value["receipt"] = json!("forge_branch");
    }
    Ok(proof)
}
/// Whether AQ already holds proof that the exact result commit is published: a
/// recovered receipt, a recorded outside merge, a fast-forward re-lease receipt
/// ([`re_lease`]) or the host's own completed publication.
pub async fn exact_published(
    db: &mut PgConnection,
    report: Uuid,
    head: &str,
) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM retained_publication_recoveries WHERE report_id=$1
           AND evidence#>>'{observation,state}'='published' AND evidence#>>'{identity,head}'=$2)
         OR EXISTS(SELECT 1 FROM delivery_external_merges WHERE report_id=$1
           AND receipt#>>'{identity,head}'=$2)
         OR EXISTS(SELECT 1 FROM retained_publication_lease_receipts WHERE report_id=$1 AND head=$2)
         OR EXISTS(SELECT 1 FROM playbook_host_operations WHERE command_name='branch.publish'
           AND status='published' AND request#>>'{result_ready,result_id}'=$1::text AND output->>'head'=$2)",
    )
    .bind(report)
    .bind(head)
    .fetch_one(db)
    .await
}
/// The refusal of a publication whose dispatch is not proven.
fn reconciliation_required() -> Completion {
    Completion {
        diagnostic: Some("reconciliation_required"),
        ..Completion::refused("unreachable")
    }
}
/// The receipt proves this exact commit is published.
fn proves(receipt: &Value, request: &Value) -> bool {
    receipt["observation"]["state"] == "published"
        && receipt["identity"]["head"] == request["result_head"]
}
/// Duplicate publications recover an existing receipt or observe the current
/// dispatch's journal exactly as `reconcile` does. They push again, the same exact
/// commit under the same lease, only when that dispatch is proven not to have
/// landed (its journal is terminal and the forge branch still equals the lease)
/// or an owner authorized it. Otherwise they refuse, and once the dispatch has
/// been refused Settings `delivery-limits.publication_refusal_limit` times the
/// result is held for its project supervisor.
/// `db` is the step's transaction, which holds the attempt lock.
pub async fn recover_step(
    pool: &PgPool,
    db: &mut PgConnection,
    delivery: &Delivery,
    target: &DeliveryTarget,
    frozen: FrozenCommand<'_>,
    now_ms: i64,
) -> Result<Completion> {
    let request = frozen.request;
    let report = request["result_ready"]["result_id"]
        .as_str()
        .ok_or(DeliveryError::InvalidInput("result"))?;
    let id = validate_target(pool, frozen, target).await?;
    let origin = (id.project_id, id.task_id, id.attempt_id, id.report_id);
    if let Some(merged) = crate::external_merge::replay(db, origin, target).await?
        && !dispatched(&mut *db, frozen.operation, id.report_id).await?
    {
        return Ok(merged.publication_replay());
    }
    let receipt: Option<Value> = sqlx::query_scalar("SELECT evidence FROM retained_publication_recoveries WHERE report_id::text=$1 AND evidence#>>'{observation,state}'='published' ORDER BY recorded_at LIMIT 1")
        .bind(report).fetch_optional(&mut *db).await?;
    // The catalog's `published` output is exactly `{head}`; the receipt stays in its table.
    let published = || Completion::new("published", json!({"head":request["result_head"]}));
    // Even a previously recovered receipt must still name this exact commit.
    if let Some(receipt) = receipt {
        return Ok(if proves(&receipt, request) {
            published()
        } else {
            reconciliation_required()
        });
    }
    // The host's own retained answer is a receipt too: a publication of this
    // exact result whose operation completed after its run stopped waiting
    // (task 2c3d4e5f) is reused by the next run, which then opens the pull
    // request. Nothing is observed or pushed again.
    if let Some(operation) = host_published(db, request).await? {
        tracing::info!(target: "aq_delivery_dispatch", %operation, duplicate = %frozen.operation,
            reason = HOST_RECEIPT, "delivery reused a completed publication of the exact result; no push");
        return Ok(published());
    }
    let Some(Observed {
        identity,
        dispatch,
        evidence,
    }) = observe_dispatch(pool, db, delivery, target, frozen).await?
    else {
        let id = validate_target(pool, frozen, target).await?;
        if let Some(receipt) = delivery
            .observe_publication(target, id.task_id, &id.head)
            .await
        {
            return Ok(Delivery::observed_publication_completion(
                &id.head, &receipt,
            ));
        }
        return Ok(reconciliation_required());
    };
    if proves(&evidence, request) {
        return Ok(published());
    }
    let limit = crate::main_sync::limits(pool)
        .await
        .map(|limits| limits.publication_refusal_limit)
        .unwrap_or_else(|_| {
            aq_role_settings::delivery::DeliveryLimits::default().publication_refusal_limit
        });
    let current = Current {
        identity: &identity,
        dispatch,
        evidence: &evidence,
        limit,
    };
    if let Some(completion) = redispatch(pool, db, delivery, target, frozen, current).await? {
        return Ok(completion);
    }
    hold_when_bounded(db, current, now_ms).await?;
    Ok(reconciliation_required())
}

/// The stable reason a duplicate publication answers `published` from the
/// host's own retained completion of the exact result (no push).
pub const HOST_RECEIPT: &str = "published_by_host_operation";

pub enum PublicationRead<'a> {
    AwaitingPullRequest,
    AtTarget(&'a DeliveryTarget),
}

/// The publication of the held result, from its exact host completion or a
/// recovered publisher receipt.
pub async fn published_result(
    db: &mut PgConnection,
    report: Uuid,
    read: PublicationRead<'_>,
) -> sqlx::Result<Option<(Uuid, String)>> {
    let target = match read {
        PublicationRead::AwaitingPullRequest => None,
        PublicationRead::AtTarget(target) => Some(json!(target)),
    };
    // A publication or launch under an older generation that only changed
    // Home source approvals is at the current target (task d4894acd).
    let host_target = crate::binding_refs::same_target_sql("o.request->'publication_target'", "$2");
    let recovered_target = crate::binding_refs::same_target_sql("r.request->'target'", "$2");
    let launched = crate::binding_refs::refs_only_sql(
        "($2#>>'{git,repository_id}')::uuid",
        "(l.execution_spec#>>'{source,repository_binding_generation}')::bigint",
        "($2#>>'{git,binding_generation}')::bigint",
    );
    sqlx::query_as(&format!(
        "SELECT publication.operation_id,p.head FROM delivery_pushed_results p
         JOIN profiled_result_heads h USING (report_id,attempt_id)
         JOIN execution_attempts a USING (attempt_id)
         JOIN profiled_launches l USING (attempt_id)
         CROSS JOIN LATERAL (
           SELECT o.operation_id,to_timestamp(o.completed_at_ms::double precision/1000) AS recorded_at
           FROM playbook_host_operations o
           WHERE o.subject_id=a.task_id::text AND o.command_name='branch.publish' AND o.status='published'
             AND o.request#>>'{{result_ready,result_id}}'=p.report_id::text
             AND o.request#>>'{{result_ready,attempt_id}}'=a.attempt_id::text
             AND o.request->>'result_head'=p.head AND o.output->>'head'=p.head
             AND ($2::jsonb IS NULL OR o.request->'publication_target' IS NULL OR {host_target})
           UNION ALL
           SELECT r.publication_operation_id,r.recorded_at FROM retained_publication_recoveries r
           WHERE r.report_id=p.report_id AND r.evidence#>>'{{identity,head}}'=p.head
             AND r.evidence#>>'{{observation,state}}'='published'
             AND ($2 IS NULL OR {recovered_target})
         ) publication
         WHERE p.report_id=$1 AND a.holds_task
           AND ($2 IS NULL OR (l.execution_spec#>>'{{source,repository_id}}'=$2#>>'{{git,repository_id}}'
             AND {launched}))
           AND (NOT $3 OR (
             NOT EXISTS(SELECT 1 FROM delivery_pull_requests r WHERE r.task_id=a.task_id)
             AND NOT EXISTS(SELECT 1 FROM playbook_host_operations x WHERE x.subject_id=a.task_id::text
               AND x.command_name='pull_request.open' AND x.status IN ('running','opened')
               AND x.request#>>'{{result_ready,result_id}}'=p.report_id::text)))
         ORDER BY publication.recorded_at,publication.operation_id LIMIT 1"
    ))
    .bind(report)
    .bind(target)
    .bind(matches!(read, PublicationRead::AwaitingPullRequest))
    .fetch_optional(db)
    .await
}

/// The `branch.publish` operation the host itself completed as `published` for
/// exactly this task, project, attempt, result and commit, at the same frozen
/// publication target, if any. Its retained answer proves the commit is on the
/// task branch as far as delivery is concerned, as `authorize_redispatch_for`
/// already treats it.
async fn host_published(db: &mut PgConnection, request: &Value) -> Result<Option<Uuid>> {
    let ready = &request["result_ready"];
    let (Some(task), Some(project), Some(attempt), Some(result), Some(head)) = (
        request["task"].as_str(),
        ready["project_id"].as_str(),
        ready["attempt_id"].as_str(),
        ready["result_id"].as_str(),
        request["result_head"].as_str(),
    ) else {
        return Ok(None);
    };
    let same = crate::binding_refs::same_target_sql("request->'publication_target'", "$6::jsonb");
    Ok(sqlx::query_scalar(
        &format!("SELECT operation_id FROM playbook_host_operations
         WHERE command_name='branch.publish' AND status='published' AND subject_id=$1
           AND request#>>'{{result_ready,task_id}}'=$1 AND request#>>'{{result_ready,project_id}}'=$2
           AND request#>>'{{result_ready,attempt_id}}'=$3 AND request#>>'{{result_ready,result_id}}'=$4
           AND request->>'result_head'=$5 AND output->>'head'=$5
           AND (request->'publication_target' IS NOT DISTINCT FROM $6::jsonb OR {same})
         ORDER BY completed_at_ms,operation_id LIMIT 1"),
    )
    .bind(task)
    .bind(project)
    .bind(attempt)
    .bind(result)
    .bind(head)
    .bind(request.get("publication_target"))
    .fetch_optional(db)
    .await?)
}

/// The host's observation of the current dispatch of one result.
struct Observed {
    identity: Identity,
    dispatch: Uuid,
    evidence: Value,
}
#[derive(Clone, Copy)]
struct Current<'a> {
    identity: &'a Identity,
    dispatch: Uuid,
    evidence: &'a Value,
    /// Settings `delivery-limits.publication_refusal_limit`.
    limit: u64,
}

/// The dispatch a result's publication stands on: its latest re-dispatch, else its first.
async fn current_dispatch(db: &mut PgConnection, report: Uuid) -> sqlx::Result<Option<Uuid>> {
    sqlx::query_scalar::<_, Option<Uuid>>(
        "SELECT COALESCE((SELECT r.operation_id FROM retained_publication_redispatches r
           WHERE r.report_id=$1 AND NOT EXISTS(SELECT 1 FROM retained_publication_redispatches n
             WHERE n.previous_operation_id=r.operation_id)),
         (SELECT operation_id FROM retained_publication_dispatches WHERE report_id=$1))",
    )
    .bind(report)
    .fetch_one(db)
    .await
}

/// Sends the same exact commit again under the same lease, when an owner authorized
/// it for the current dispatch or the host proves that dispatch did not land.
/// `None` when neither holds; nothing is recorded or pushed then.
async fn redispatch(
    pool: &PgPool,
    db: &mut PgConnection,
    delivery: &Delivery,
    target: &DeliveryTarget,
    frozen: FrozenCommand<'_>,
    current: Current<'_>,
) -> Result<Option<Completion>> {
    let Current {
        identity,
        dispatch,
        evidence,
        limit,
    } = current;
    let lease = frozen.request["expected_old"].as_str();
    // This request is the dispatch itself (a step after a lost answer): never twice.
    if dispatch == frozen.operation || evidence["publication"]["expected_old"].as_str() != lease {
        return Ok(None);
    }
    let authorized: Option<Uuid> = sqlx::query_scalar(
        "SELECT operation_id FROM retained_publication_redispatch_requests
         WHERE publication_operation_id=$1 AND report_id=$2",
    )
    .bind(dispatch)
    .bind(identity.report_id)
    .fetch_optional(&mut *db)
    .await?;
    let journal = &evidence["publisher"];
    let (cause, forge) = match authorized {
        Some(_) => ("operator", Value::Null),
        None => {
            // Only a settled journal: a pending dispatch may still land.
            let terminal = matches!(journal["status"].as_str(), Some("complete" | "failed"))
                && journal["published"] != true;
            if !terminal {
                return Ok(None);
            }
            // Automatic re-dispatches since the last authorized one are bounded too.
            let automatic: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM retained_publication_redispatches WHERE report_id=$1
                 AND cause='not_landed' AND created_at>COALESCE((SELECT max(created_at)
                   FROM retained_publication_redispatches WHERE report_id=$1 AND cause='operator'),'-infinity')",
            )
            .bind(identity.report_id)
            .fetch_one(&mut *db)
            .await?;
            if u64::try_from(automatic).unwrap_or(u64::MAX) >= limit {
                return Ok(None);
            }
            match delivery.observe_task_branch(target, identity.task_id).await {
                Ok(head) if head.as_deref() == lease => ("not_landed", json!(head)),
                _ => return Ok(None),
            }
        }
    };
    let record = json!({"observation_id":evidence["operation_id"],"publisher":journal,
        "forge_head":forge,"lease":lease,"head":identity.head});
    if !explicit_dispatch(db, identity.report_id).await?
        && crate::result_guard::owner_draft(delivery, target, identity.task_id).await?
    {
        use crate::result_guard::{OWNER_DRAFT, completion, record_hold};
        record_hold(
            db,
            identity.task_id,
            identity.report_id,
            OWNER_DRAFT,
            chrono::Utc::now().timestamp_millis(),
        )
        .await?;
        return Ok(Some(completion(OWNER_DRAFT)));
    }
    // Task 36719f1d: an automatic redispatch onto a pull request queued at
    // another head is refused by the forge as well; dequeue or hold first.
    let now_ms = chrono::Utc::now().timestamp_millis();
    let publication =
        identity.queue_publication(frozen.operation, frozen.request, authorized.is_some());
    if let Some(Step::Done(held)) =
        crate::queue_lock::before_dispatch(db, (delivery, target), &publication, now_ms).await?
    {
        return Ok(Some(held));
    }
    // Committed before Git is called, under the same lock as the first dispatch.
    let mut tx = pool.begin().await?;
    lock_publication(&mut tx, identity.report_id).await?;
    let origin = (
        identity.project_id,
        identity.task_id,
        identity.attempt_id,
        identity.report_id,
    );
    if current_dispatch(&mut tx, identity.report_id).await? != Some(dispatch)
        || crate::external_merge::replay(&mut tx, origin, target)
            .await?
            .is_some()
    {
        return Ok(None);
    }
    let inserted = sqlx::query("INSERT INTO retained_publication_redispatches(operation_id,report_id,previous_operation_id,cause,authorization_id,evidence) VALUES($1,$2,$3,$4,$5,$6) ON CONFLICT DO NOTHING")
        .bind(frozen.operation).bind(identity.report_id).bind(dispatch).bind(cause).bind(authorized).bind(&record)
        .execute(&mut *tx).await?.rows_affected() == 1;
    tx.commit().await?;
    if !inserted {
        return Ok(None);
    }
    let mut step = delivery
        .branch_publish_from(
            TaskOperation::new(frozen.operation, target, identity.task_id),
            lease,
            Some(&identity.head),
            identity.candidate(),
        )
        .await;
    if let Step::Done(completion) = &mut step {
        crate::queue_lock::classify_refusal(
            db,
            (delivery, target),
            &publication,
            completion,
            now_ms,
        )
        .await?;
    }
    Ok(Some(match step {
        Step::Done(completion) => completion,
        Step::Retry(_) => Completion {
            diagnostic: Some("git_transport"),
            ..Completion::refused("unreachable")
        },
    }))
}

/// After Settings `publication_refusal_limit` host observations of the same
/// unproven dispatch, stop announcing the result: hold it for the project
/// supervisor (`supervisor_hold_waits`), naming the result. A decision already
/// recorded on the result is kept.
async fn hold_when_bounded(db: &mut PgConnection, current: Current<'_>, now_ms: i64) -> Result<()> {
    let refused: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM retained_publication_recovery_requests
         WHERE publication_operation_id=$1 AND report_id=$2 AND request->>'actor_id'=$3",
    )
    .bind(current.dispatch)
    .bind(current.identity.report_id)
    .bind(Uuid::nil().to_string())
    .fetch_one(&mut *db)
    .await?;
    if u64::try_from(refused).unwrap_or(u64::MAX) >= current.limit {
        sqlx::query("INSERT INTO delivery_decisions(result_id,task_id,decision,reason,decided_at_ms) VALUES($1,$2,'held',$3,$4) ON CONFLICT(result_id) DO NOTHING")
            .bind(current.identity.report_id)
            .bind(current.identity.task_id)
            .bind(PUBLICATION_HOLD)
            .bind(now_ms.max(1))
            .execute(&mut *db)
            .await?;
    }
    Ok(())
}

/// The delivery hold reason of a publication refused the Settings-bounded number of times.
pub const PUBLICATION_HOLD: &str = "publication_stuck";

/// The delivery hold reason of a result whose publication was refused before
/// dispatch, with the same reason, the Settings-bounded number of times
/// (`crate::commands::retired`).
pub const REFUSAL_HOLD: &str = "publication_refused";

/// A permanent refusal from the playbook host. Only operator redispatch lifts it.
pub const HOST_REFUSAL_HOLD: &str = "publication_host_refused";

/// The host's own observation of the current dispatch, recorded like an owner's
/// (actor nil). `None` when no dispatch is recorded or a check refuses it.
async fn observe_dispatch(
    pool: &PgPool,
    db: &mut PgConnection,
    delivery: &Delivery,
    target: &DeliveryTarget,
    frozen: FrozenCommand<'_>,
) -> Result<Option<Observed>> {
    let identity = validate_target(pool, frozen, target).await?;
    let Some(dispatch) = current_dispatch(db, identity.report_id).await? else {
        return Ok(None);
    };
    // One recovery ID per duplicate request: its retries replay one observation.
    let hash = <sha2::Sha256 as sha2::Digest>::digest(
        [
            frozen.operation.as_bytes().as_slice(),
            b"retained_publication.recover",
        ]
        .concat(),
    );
    let operation =
        uuid::Builder::from_custom_bytes(hash[..16].try_into().expect("16 bytes")).into_uuid();
    match observe(
        RequestWriter::Independent(pool),
        db,
        delivery,
        target,
        &identity,
        operation,
        dispatch,
        Uuid::nil(),
    )
    .await
    {
        Ok(Observation::RequestPrepared) => unreachable!("independent request write committed"),
        Ok(Observation::Finished(evidence)) => Ok(Some(Observed {
            identity,
            dispatch,
            evidence,
        })),
        Err(DeliveryError::InvalidInput(_) | DeliveryError::IdempotencyConflict) => Ok(None),
        Err(e) => Err(e),
    }
}

/// `result.publication.redispatch`: queue first publication or authorize sending
/// the current dispatch's exact commit again under its lease. The delivery host
/// does the push. Repeating the operation ID returns the same receipt; another
/// ID for the same first publication or dispatch conflicts.
pub async fn authorize_redispatch(
    pool: &PgPool,
    identity: &Identity,
    operation: Uuid,
    actor: Uuid,
) -> Result<Value> {
    authorize_redispatch_for(pool, identity, operation, actor, None).await
}

/// An explicit request authorizes only the first publication or its named
/// dispatch. Automated redispatch and pre-policy requests carry no override.
pub(crate) async fn explicit_dispatch(db: &mut PgConnection, report: Uuid) -> Result<bool> {
    let current = current_dispatch(db, report).await?;
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM retained_publication_redispatch_requests r
         WHERE r.report_id=$1 AND r.publication_operation_id IS NOT DISTINCT FROM $2
           AND r.request->'policy_override'='true'::jsonb)",
    )
    .bind(report)
    .bind(current)
    .fetch_one(db)
    .await?)
}

/// Also fence the dispatch that was observed by an automated recovery action.
pub async fn authorize_redispatch_for(
    pool: &PgPool,
    identity: &Identity,
    operation: Uuid,
    actor: Uuid,
    expected_dispatch: Option<Uuid>,
) -> Result<Value> {
    let recorded = self::identity(
        &mut *pool.acquire().await?,
        identity.project_id,
        identity.report_id,
        &identity.revision,
        identity.repository_id,
    )
    .await?;
    if recorded != *identity {
        return Err(DeliveryError::InvalidInput("retained identity differs"));
    }
    if operation.is_nil() {
        return Err(DeliveryError::InvalidInput(
            "redispatch needs its own operation ID",
        ));
    }
    let mut tx = pool.begin().await?;
    // The attempt first, then the result: the order a host step takes them.
    let eligible: Option<bool> = sqlx::query_scalar(
        "SELECT a.holds_task AND h.report_id=$2
         AND ah.state#>>'{stop,kind}'='stopped' AND ah.state->'revoked'='false'::jsonb
         AND ah.state->>'cancellation_id' IS NULL
         FROM execution_attempts a JOIN profiled_result_heads h USING(attempt_id)
         JOIN profiled_authority_hot ah USING(attempt_id) WHERE a.attempt_id=$1 FOR UPDATE OF a,h",
    )
    .bind(identity.attempt_id)
    .bind(identity.report_id)
    .fetch_optional(&mut *tx)
    .await?;
    lock_publication(&mut tx, identity.report_id).await?;
    if let Some(stored) = sqlx::query_scalar::<_, Value>(
        "SELECT request FROM retained_publication_redispatch_requests WHERE operation_id=$1",
    )
    .bind(operation)
    .fetch_optional(&mut *tx)
    .await?
    {
        if stored["identity"] != json!(identity)
            || stored["actor_id"] != json!(actor)
            || expected_dispatch
                .is_some_and(|dispatch| stored["publication_operation_id"] != json!(dispatch))
        {
            return Err(DeliveryError::IdempotencyConflict);
        }
        return Ok(stored);
    }
    if eligible != Some(true) {
        return Err(DeliveryError::InvalidInput(
            "result is no longer held and eligible",
        ));
    }
    if crate::reviewed_revision::receipt(&mut tx, identity.report_id)
        .await?
        .is_some()
    {
        return Err(DeliveryError::InvalidInput(
            "a reviewed correction already delivered this task",
        ));
    }
    let dispatch = current_dispatch(&mut tx, identity.report_id).await?;
    if dispatch.is_none() && dispatched(&mut *tx, Uuid::nil(), identity.report_id).await? {
        return Err(DeliveryError::InvalidInput(
            "prior publication has no redispatchable fence",
        ));
    }
    if expected_dispatch.is_some_and(|expected| Some(expected) != dispatch) {
        return Err(DeliveryError::IdempotencyConflict);
    }
    if exact_published(&mut tx, identity.report_id, &identity.head).await? {
        // `result.publication.reconcile` records the receipt and lifts the hold.
        return Err(DeliveryError::InvalidInput(
            "the exact result is already published",
        ));
    }
    let explicit = expected_dispatch.is_none() && !actor.is_nil();
    if !explicit
        && sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM delivery_decisions
             WHERE result_id=$1 AND decision='held' AND reason=$2)",
        )
        .bind(identity.report_id)
        .bind(HOST_REFUSAL_HOLD)
        .fetch_one(&mut *tx)
        .await?
    {
        return Err(DeliveryError::InvalidInput(
            "permanent host refusal requires operator redispatch",
        ));
    }
    let repaired = explicit
        && dispatch.is_none()
        && crate::git_grant::repaired_base(&mut tx, identity.report_id).await?;
    // Only an explicit publication request can clear a protected result hold.
    let cleared = sqlx::query(
        "DELETE FROM delivery_decisions WHERE result_id=$1 AND task_id=$2 AND decision='held'
         AND (reason IN ($3,$4) OR ($5 AND reason IN ($6,$7,$8,$10))
             OR ($9 AND reason='policy'))",
    )
    .bind(identity.report_id)
    .bind(identity.task_id)
    .bind(PUBLICATION_HOLD)
    .bind(REFUSAL_HOLD)
    .bind(explicit)
    .bind(crate::result_guard::OWNER_DRAFT)
    .bind(crate::result_guard::ACTORLESS_LINEAGE)
    .bind(HOST_REFUSAL_HOLD)
    .bind(repaired)
    .bind(crate::queue_lock::PR_IN_MERGE_QUEUE)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        > 0;
    if dispatch.is_none() {
        let decided: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM delivery_decisions WHERE result_id=$1)",
        )
        .bind(identity.report_id)
        .fetch_one(&mut *tx)
        .await?;
        if decided {
            return Err(DeliveryError::InvalidInput(
                "result already has a delivery decision",
            ));
        }
    }
    let state = if dispatch.is_some() {
        "authorized"
    } else {
        "queued"
    };
    let receipt = json!({"operation_id":operation,"state":state,"identity":identity,
        "actor_id":actor,"publication_operation_id":dispatch,"target_ref":task_branch(identity.task_id),
        "hold_cleared":cleared,"policy_override":explicit});
    let inserted = sqlx::query("INSERT INTO retained_publication_redispatch_requests(operation_id,report_id,publication_operation_id,actor_id,request) VALUES($1,$2,$3,$4,$5) ON CONFLICT DO NOTHING")
        .bind(operation).bind(identity.report_id).bind(dispatch).bind(actor).bind(&receipt)
        .execute(&mut *tx).await?.rows_affected() == 1;
    if !inserted {
        // This operation ID or publication slot already has a request.
        return Err(DeliveryError::IdempotencyConflict);
    }
    tx.commit().await?;
    Ok(receipt)
}

/// One selected original operation and its publisher journal. An unavailable journal
/// stays explicit; it never proves the original dispatch failed or permits a new one.
pub async fn inspect_operation(
    pool: &PgPool,
    delivery: &Delivery,
    target: &DeliveryTarget,
    identity: &Identity,
    original: Uuid,
) -> Result<Value> {
    let row = sqlx::query("SELECT request,subject_id,status,output FROM playbook_host_operations WHERE operation_id=$1 AND command_name='branch.publish'")
        .bind(original).fetch_optional(pool).await?.ok_or(DeliveryError::InvalidInput("publication not found"))?;
    let request: Value = row.get("request");
    if !identity.matches(&request, row.get("subject_id"))
        || !identity
            .matches_target(&mut *pool.acquire().await?, &request, target)
            .await?
    {
        return Err(DeliveryError::InvalidInput(
            "publication identity or repository binding differs",
        ));
    }
    let receipt: Option<Value> = sqlx::query_scalar("SELECT evidence FROM retained_publication_recoveries WHERE report_id=$1 AND publication_operation_id=$2 ORDER BY recorded_at DESC,operation_id LIMIT 1")
        .bind(identity.report_id).bind(original).fetch_optional(pool).await?;
    let publication = summary(
        original,
        row.get("status"),
        &request,
        &row.get::<Option<Value>, _>("output").unwrap_or(Value::Null),
    );
    let publisher = match pre_dispatch_publisher(&publication) {
        Some(evidence) => evidence,
        None => {
            identity
                .inspect_publisher(delivery, target, original, &request)
                .await
        }
    };
    Ok(
        json!({"publication":publication,"frozen_target":request["publication_target"]["git"],
        "recovery_receipt":receipt,"publisher":publisher}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publication_summary_exposes_only_protocol_labels_and_oids() {
        let private = "private hook or remote text";
        let request = json!({"expected_old":private,"result_head":private,"answer_note":private});
        let evidence = summary(
            Uuid::new_v4(),
            private,
            &request,
            &json!({"reason":private}),
        );
        assert!(!evidence.to_string().contains(private));
        for field in ["status", "expected_old", "head", "diagnostic", "reason"] {
            assert!(evidence[field].is_null(), "{field}");
        }
        let request = json!({"expected_old":"b".repeat(40),"result_head":"a".repeat(40),"answer_note":"remote_rejected"});
        let evidence = summary(
            Uuid::new_v4(),
            "refused",
            &request,
            &json!({"reason":"unreachable"}),
        );
        assert_eq!(evidence["status"], "refused");
        assert_eq!(evidence["expected_old"], request["expected_old"]);
        assert_eq!(evidence["head"], request["result_head"]);
        assert_eq!(evidence["diagnostic"], "remote_rejected");
        assert_eq!(evidence["reason"], "unreachable");
        assert!(evidence["rejection_class"].is_null());
        // Task 36719f1d: the recorded class, bounded; never other text.
        for (recorded, shown) in [
            ("merge_queue_locked", "merge_queue_locked"),
            ("remote: private hook text", "unknown"),
        ] {
            let mut classified = request.clone();
            classified["rejection_class"] = json!(recorded);
            let evidence = summary(
                Uuid::new_v4(),
                "refused",
                &classified,
                &json!({"reason":"unreachable"}),
            );
            assert_eq!(evidence["rejection_class"], shown);
            assert_eq!(evidence["diagnostic"], "remote_rejected");
        }
        let mut held = request;
        held["answer_note"] = json!("publication_indeterminate");
        assert_eq!(
            summary(Uuid::new_v4(), "refused", &held, &Value::Null)["diagnostic"],
            "publication_indeterminate"
        );
    }

    #[test]
    fn retained_publication_summary_names_the_pre_dispatch_blocker() {
        let operation = Uuid::new_v4();
        let output = json!({"reason":"unreachable"});
        for (detail, action) in [
            ("object_unavailable", "re-upload"),
            ("retention_not_found", "re-upload"),
            (
                crate::result_guard::OWNER_DRAFT,
                "result.publication.redispatch",
            ),
            (crate::queue_lock::PR_IN_MERGE_QUEUE, "pull_request.dequeue"),
        ] {
            let request = json!({"answer_note":format!("publication_not_dispatched: {detail}")});
            let evidence = summary(operation, "refused", &request, &output);
            assert_eq!(evidence["blocking_reason"], detail);
            assert!(
                evidence["required_action"]
                    .as_str()
                    .unwrap()
                    .contains(action)
            );
            assert_eq!(
                pre_dispatch_publisher(&evidence),
                Some(json!({"state":"not_dispatched","operation_id":operation}))
            );
            assert!(
                pre_dispatch_publisher(&summary(operation, "running", &request, &output)).is_none()
            );
        }
    }
}
