//! The external merge's one record per result, its immutable receipt and the
//! lookup the delivery playbook's replays use.
use super::{KIND, Merged, Result};
use crate::{DeliveryError, commands::DeliveryTarget, retained_publication::Identity};
use serde_json::{Value, json};
use sqlx::{PgConnection, Row};
use uuid::Uuid;

/// A recorded external merge, as the playbook's replays answer it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recorded {
    pub operation_id: Uuid,
    pub pull_request: u64,
    pub url: String,
    /// The exact retained head the merge delivered.
    pub result_head: String,
    pub merge_sha: String,
}

/// The immutable forge receipt for a protected-base merge of the exact
/// retained PR head. The merge evidence row must corroborate its destination
/// and commit before the receipt can be used for a squash proof.
#[derive(Debug, PartialEq, Eq, serde::Serialize)]
pub struct Exact {
    pub merge_operation_id: Uuid,
    pub pull_request: i64,
    pub merge_sha: String,
}

pub async fn exact(
    db: &mut PgConnection,
    identity: &Identity,
    target: &DeliveryTarget,
) -> Result<Option<Exact>> {
    let reference = format!("refs/heads/{}", target.default_branch);
    let same = crate::binding_refs::same_target_sql("m.target", "$5");
    let row = sqlx::query_as(
        &format!("SELECT x.operation_id,m.pull_request,m.merge_sha
         FROM delivery_external_merges x JOIN delivery_merge_evidence m USING(operation_id)
         WHERE x.report_id=$1 AND x.task_id=$2 AND x.attempt_id=$3 AND m.result_id=$1
           AND m.task_id=$2 AND m.attempt_id=$3 AND m.project_id=$4 AND {same}
           AND m.target_ref=$6 AND m.expected_head_sha=$7
           AND x.receipt->'identity'=$8 AND x.receipt @> $9
           AND x.receipt->'operation_id'=to_jsonb(x.operation_id)
           AND x.receipt->'actor_id'=to_jsonb(x.actor_id)
           AND x.receipt#>'{{merged,pull_request}}'=to_jsonb(m.pull_request)
           AND x.receipt#>'{{merged,merge_sha}}'=to_jsonb(m.merge_sha)"),
    )
    .bind(identity.report_id)
    .bind(identity.task_id)
    .bind(identity.attempt_id)
    .bind(identity.project_id)
    .bind(serde_json::to_value(target)?)
    .bind(&reference)
    .bind(&identity.head)
    .bind(serde_json::to_value(identity)?)
    .bind(json!({"kind":KIND,"state":"recorded","target_ref":reference,
        "merged":{"fit":"exact","pull_request_head":identity.head,"base_branch":target.default_branch}}))
    .fetch_optional(db)
    .await?;
    Ok(
        row.map(|(merge_operation_id, pull_request, merge_sha)| Exact {
            merge_operation_id,
            pull_request,
            merge_sha,
        }),
    )
}

/// The receipt of `operation`, or of the result's earlier recovery under
/// another operation: a result's merge is recorded at most once. The same
/// operation must name the same result and actor.
pub async fn recorded(
    db: &mut PgConnection,
    identity: &Identity,
    operation: Uuid,
    actor: Uuid,
) -> Result<Option<Value>> {
    let own: Option<Value> =
        sqlx::query_scalar("SELECT receipt FROM delivery_external_merges WHERE operation_id=$1")
            .bind(operation)
            .fetch_optional(&mut *db)
            .await?;
    if let Some(receipt) = own {
        if receipt["identity"] != json!(identity) || receipt["actor_id"] != json!(actor) {
            return Err(DeliveryError::IdempotencyConflict);
        }
        return Ok(Some(receipt));
    }
    Ok(
        sqlx::query_scalar("SELECT receipt FROM delivery_external_merges WHERE report_id=$1")
            .bind(identity.report_id)
            .fetch_optional(&mut *db)
            .await?,
    )
}

/// Records the verified merge once: the merge evidence the playbook's own
/// merge would record, the task's merged pull request for `work.read`, and
/// the immutable receipt. A merge the playbook already recorded for the
/// result is not recorded again. Call inside the caller's transaction, after
/// its own fences; returns the receipt that holds.
pub async fn record(
    db: &mut PgConnection,
    (target, identity): (&DeliveryTarget, &Identity),
    (operation, actor): (Uuid, Uuid),
    merged: &Merged,
    now_ms: i64,
) -> Result<Value> {
    if operation.is_nil() || now_ms <= 0 {
        return Err(DeliveryError::InvalidInput(
            "an external merge needs its own operation ID",
        ));
    }
    crate::retained_publication::lock_publication(db, identity.report_id).await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,223))")
        .bind(identity.report_id.to_string())
        .execute(&mut *db)
        .await?;
    if let Some(receipt) = recorded(db, identity, operation, actor).await? {
        return Ok(receipt);
    }
    if crate::reviewed_revision::receipt(db, identity.report_id)
        .await?
        .is_some()
    {
        return Err(DeliveryError::InvalidInput(
            "the task has a separate reviewed correction",
        ));
    }
    let delivered: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM delivery_merge_evidence WHERE result_id=$1)",
    )
    .bind(identity.report_id)
    .fetch_one(&mut *db)
    .await?;
    if delivered {
        return Err(DeliveryError::InvalidInput(
            "delivery already recorded a merge of this result",
        ));
    }
    let number =
        i64::try_from(merged.pull_request).map_err(|_| DeliveryError::InvalidInput("number"))?;
    let main_ref = format!("refs/heads/{}", target.default_branch);
    sqlx::query(
        "INSERT INTO delivery_merge_evidence(operation_id,project_id,task_id,attempt_id,result_id,
         pull_request,target,target_ref,expected_head_sha,merge_sha,observed_at_ms)
         VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11)",
    )
    .bind(operation)
    .bind(identity.project_id)
    .bind(identity.task_id)
    .bind(identity.attempt_id)
    .bind(identity.report_id)
    .bind(number)
    .bind(serde_json::to_value(target)?)
    .bind(&main_ref)
    .bind(&identity.head)
    .bind(&merged.merge_sha)
    .bind(now_ms)
    .execute(&mut *db)
    .await?;
    // `work.read` shows the merged pull request. The manual merge command
    // separately schedules the original result for replay.
    let checks = if merged.required_checks.is_empty() {
        "none"
    } else {
        "passed"
    };
    sqlx::query(
        "INSERT INTO delivery_pull_requests(task_id,number,url,state,mergeable,checks_state,
         checks_failed,checks_head,checks_log_head,checks_log_tail,updated_at_ms)
         VALUES($1,$2,$3,'merged','unknown',$4,'[]',$5,NULL,NULL,$6)
         ON CONFLICT(task_id) DO UPDATE SET number=$2,url=$3,state='merged',mergeable='unknown',
         checks_state=$4,checks_failed='[]',checks_head=$5,checks_log_head=NULL,
         checks_log_tail=NULL,updated_at_ms=$6",
    )
    .bind(identity.task_id)
    .bind(number)
    .bind(&merged.url)
    .bind(checks)
    .bind(&merged.pull_request_head)
    .bind(now_ms)
    .execute(&mut *db)
    .await?;
    let receipt = json!({"kind":KIND,"operation_id":operation,"state":"recorded",
        "identity":identity,"actor_id":actor,"target_ref":main_ref,"merged":merged,
        "recorded_at_ms":now_ms});
    sqlx::query(
        "INSERT INTO delivery_external_merges(operation_id,report_id,task_id,attempt_id,actor_id,receipt)
         VALUES($1,$2,$3,$4,$5,$6)",
    )
    .bind(operation)
    .bind(identity.report_id)
    .bind(identity.task_id)
    .bind(identity.attempt_id)
    .bind(actor)
    .bind(&receipt)
    .execute(&mut *db)
    .await?;
    Ok(receipt)
}

/// The recorded external merge of exactly this result (`result_ready`'s
/// project, task, attempt and result) at the project's current delivery
/// target, for the delivery playbook's replays.
pub async fn replay(
    db: &mut PgConnection,
    (project, task, attempt, result): (Uuid, Uuid, Uuid, Uuid),
    target: &DeliveryTarget,
) -> Result<Option<Recorded>> {
    let same = crate::binding_refs::same_target_sql("m.target", "$5");
    let row = sqlx::query(&format!(
        "SELECT x.operation_id,m.pull_request,x.receipt#>>'{{merged,url}}' AS url,
           m.expected_head_sha,m.merge_sha
         FROM delivery_external_merges x JOIN delivery_merge_evidence m USING(operation_id)
         WHERE x.report_id=$1 AND x.task_id=$2 AND x.attempt_id=$3 AND m.result_id=$1
           AND m.task_id=$2 AND m.attempt_id=$3 AND m.project_id=$4 AND {same}
           AND m.target_ref=$6"
    ))
    .bind(result)
    .bind(task)
    .bind(attempt)
    .bind(project)
    .bind(serde_json::to_value(target)?)
    .bind(format!("refs/heads/{}", target.default_branch))
    .fetch_optional(&mut *db)
    .await?;
    let Some(row) = row else { return Ok(None) };
    Ok(Some(Recorded {
        operation_id: row.get("operation_id"),
        pull_request: u64::try_from(row.get::<i64, _>("pull_request"))
            .map_err(|_| DeliveryError::Protocol)?,
        url: row
            .get::<Option<String>, _>("url")
            .ok_or(DeliveryError::Protocol)?,
        result_head: row.get("expected_head_sha"),
        merge_sha: row.get("merge_sha"),
    }))
}
