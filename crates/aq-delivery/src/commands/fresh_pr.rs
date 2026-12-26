//! Explicit recovery of an already published result stranded behind a finished PR.
use super::{Delivery, DeliveryTarget, PullRequestState, pull_request_text, task_branch};
use crate::{DeliveryError, Result, admission_holds::Task, retained_publication as publication};
use publication::Identity;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

impl Delivery {
    /// Read-only eligibility checks. Ancestry uses the forge's current target
    /// SHA, rather than AQ's potentially stale last main-sync observation.
    pub async fn fresh_pull_request_refusal(
        &self,
        target: &DeliveryTarget,
        id: &Identity,
        number: u64,
    ) -> Result<Option<&'static str>> {
        self.fresh_refusal(target, id, number, Opening::Manual)
            .await
    }

    /// [`Self::fresh_pull_request_refusal`]; an automatic opening also
    /// refuses a recorded pull request that merged.
    async fn fresh_refusal(
        &self,
        target: &DeliveryTarget,
        id: &Identity,
        number: u64,
        opening: Opening,
    ) -> Result<Option<&'static str>> {
        let repo = &target.github;
        let old = self
            .github
            .pull_request(repo, number)
            .await
            .map_err(|e| DeliveryError::forge(&e))?;
        if old.number == number && old.state == PullRequestState::Open {
            return Ok(Some("open_pull_request_exists"));
        }
        if opening == Opening::Automatic
            && old.number == number
            && old.state == PullRequestState::Merged
        {
            return Ok(Some("recorded_pull_request_merged"));
        }
        if old.number != number || !super::finished_elsewhere(&old, &id.head, None) {
            return Ok(Some("recorded_pull_request_not_finished_elsewhere"));
        }
        if let Some(reason) = self.fresh_head_refusal(target, id).await? {
            return Ok(Some(reason));
        }
        if self
            .github
            .branch_open_pull_request(repo, &task_branch(id.task_id))
            .await
            .map_err(|e| DeliveryError::forge(&e))?
            .is_some()
        {
            return Ok(Some("open_pull_request_exists"));
        }
        Ok(None)
    }

    async fn fresh_head_refusal(
        &self,
        target: &DeliveryTarget,
        id: &Identity,
    ) -> Result<Option<&'static str>> {
        let repo = &target.github;
        let main = self
            .github
            .branch_head(repo, &target.default_branch)
            .await
            .map_err(|e| DeliveryError::forge(&e))?
            .ok_or(DeliveryError::InvalidInput("target_branch_missing"))?;
        if main == id.head
            || self
                .github
                .compare_commits(repo, &id.head, &main, false)
                .await
                .map_err(|e| DeliveryError::forge(&e))?
                .descends_from(&id.head)
        {
            return Ok(Some("result_head_already_on_target"));
        }
        if self
            .github
            .branch_head(repo, &task_branch(id.task_id))
            .await
            .map_err(|e| DeliveryError::forge(&e))?
            .as_deref()
            != Some(&id.head)
        {
            return Ok(Some("task_branch_head_differs_from_retained_result"));
        }
        Ok(None)
    }
}

/// Who asked for a fresh pull request.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Opening {
    /// `result.pull_request.open` by an owner or supervisor.
    Manual,
    /// Delivery itself, for a result held `pull_request_closed`.
    Automatic,
}

/// The fixed actor of delivery's own openings ([`open_after_closed_pull_request`]).
pub fn automatic_opening_actor() -> Uuid {
    Uuid::new_v5(
        &Uuid::NAMESPACE_OID,
        b"aq.delivery.closed-pull-request.actor",
    )
}

/// The one operation delivery uses to replace `previous`, the task's recorded
/// pull request, for result `report`. Every pass and replay reuses it.
pub fn automatic_opening_operation(report: Uuid, previous: u64) -> Uuid {
    Uuid::new_v5(
        &report,
        format!("aq.delivery.closed-pull-request/{previous}").as_bytes(),
    )
}

/// A result delivery holds `pull_request_closed` that may need a fresh PR.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClosedPullRequestHold {
    pub project_id: Uuid,
    pub repository_id: Uuid,
    pub report_id: Uuid,
    pub revision: String,
    pub previous_pull_request: u64,
}

/// Results held `pull_request_closed` that are their task's current result
/// and whose recorded pull request has no finished automatic opening yet, in
/// random order so a result that keeps failing does not starve the others.
/// An interrupted opening (no response) stays listed so it is recovered.
pub async fn closed_pull_request_holds(
    pool: &PgPool,
    limit: i64,
) -> Result<Vec<ClosedPullRequestHold>> {
    let rows: Vec<(Uuid, String, String, String, i64)> = sqlx::query_as(
        "SELECT d.result_id,r.report_digest,l.execution_spec#>>'{lifecycle,project_id}',
           l.execution_spec#>>'{source,repository_id}',pr.number
         FROM delivery_decisions d
         JOIN delivery_pull_requests pr ON pr.task_id=d.task_id
         JOIN profiled_result_reports r ON r.report_id=d.result_id
         JOIN profiled_result_heads h ON h.attempt_id=r.attempt_id AND h.report_id=r.report_id
         JOIN execution_attempts a ON a.attempt_id=r.attempt_id AND a.task_id=d.task_id AND a.holds_task
         JOIN profiled_launches l ON l.attempt_id=r.attempt_id
         WHERE d.decision='held' AND d.reason='pull_request_closed'
           AND NOT EXISTS(SELECT 1 FROM retained_pull_request_openings o
             WHERE o.report_id=d.result_id AND o.response IS NOT NULL
               AND o.request->>'automatic'='true'
               AND o.prepared->>'previous_pull_request'=pr.number::text)
         ORDER BY random() LIMIT $1",
    )
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|(report_id, revision, project, repository, number)| {
            Some(ClosedPullRequestHold {
                project_id: Uuid::parse_str(&project).ok()?,
                repository_id: Uuid::parse_str(&repository).ok()?,
                report_id,
                revision,
                previous_pull_request: u64::try_from(number).ok()?,
            })
        })
        .collect())
}

/// Delivery's own recovery of a result held `pull_request_closed`: when the
/// task's only recorded pull request closed without merging and the task
/// branch was republished at the exact result head, open a fresh pull request
/// against the protected target, record it on the task and clear the hold, as
/// [`open_retained_pull_request`] does. It applies the same refusals, plus
/// `recorded_pull_request_merged`, under one operation per recorded pull
/// request ([`automatic_opening_operation`]), so a replay or an interrupted
/// create never opens a second pull request.
pub async fn open_after_closed_pull_request(
    pool: &PgPool,
    delivery: &Delivery,
    target: &DeliveryTarget,
    id: &Identity,
    previous: u64,
    now_ms: i64,
) -> Result<Value> {
    let operation = automatic_opening_operation(id.report_id, previous);
    let actor = automatic_opening_actor();
    open(
        pool,
        delivery,
        target,
        id,
        (operation, actor),
        now_ms,
        Opening::Automatic,
    )
    .await
}

/// Owner/global supervisor/project supervisor recovery. Persist intent before
/// creating a PR, then recover an interrupted create by finding the open PR.
/// The admission lock orders this operation against normal delivery and holds.
pub async fn open_retained_pull_request(
    pool: &PgPool,
    delivery: &Delivery,
    target: &DeliveryTarget,
    id: &Identity,
    operation: Uuid,
    actor: Uuid,
    now_ms: i64,
) -> Result<Value> {
    open(
        pool,
        delivery,
        target,
        id,
        (operation, actor),
        now_ms,
        Opening::Manual,
    )
    .await
}

async fn open(
    pool: &PgPool,
    delivery: &Delivery,
    target: &DeliveryTarget,
    id: &Identity,
    (operation, actor): (Uuid, Uuid),
    now_ms: i64,
    opening: Opening,
) -> Result<Value> {
    if operation.is_nil() || actor.is_nil() {
        return Err(DeliveryError::InvalidInput(
            "opening a pull request needs an operation and actor",
        ));
    }
    if !id.accepts(&mut *pool.acquire().await?, target).await? {
        return Err(DeliveryError::InvalidInput("retained target differs"));
    }
    let task = Task {
        project: id.project_id,
        task: id.task_id,
    };
    let mut request = json!({"identity":id,"actor_id":actor,"target":target});
    if opening == Opening::Automatic {
        request["automatic"] = json!(true);
    }
    let mut tx = pool.begin().await?;
    task.lock(&mut tx).await?;
    let stored: Option<(Value, Option<Value>, Value)> = sqlx::query_as(
        "SELECT request,response,prepared FROM retained_pull_request_openings WHERE operation_id=$1",
    ).bind(operation).fetch_optional(&mut *tx).await?;
    let prepared = if let Some((original, response, prepared)) = stored {
        if original != request {
            return Err(DeliveryError::IdempotencyConflict);
        }
        if let Some(response) = response {
            return Ok(response);
        }
        prepared
    } else {
        let recorded = publication::identity(
            &mut tx,
            id.project_id,
            id.report_id,
            &id.revision,
            id.repository_id,
        )
        .await?;
        if recorded != *id {
            return Err(DeliveryError::InvalidInput("retained identity differs"));
        }
        let decision: Option<String> = sqlx::query_scalar("SELECT COALESCE(reason,decision) FROM delivery_decisions WHERE result_id=$1 AND NOT (decision='held' AND reason='pull_request_closed')")
            .bind(id.report_id).fetch_optional(&mut *tx).await?;
        if decision.is_some() {
            return Err(DeliveryError::InvalidInput(
                "result has another delivery decision",
            ));
        }
        if opening == Opening::Automatic {
            let held: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM delivery_decisions WHERE result_id=$1 AND decision='held' AND reason='pull_request_closed')")
                .bind(id.report_id).fetch_one(&mut *tx).await?;
            if !held {
                return Err(DeliveryError::InvalidInput(
                    "result is not held pull_request_closed",
                ));
            }
        }
        let current = task.revision(&mut tx).await?;
        if current.result_id != Some(id.report_id) {
            return Err(DeliveryError::InvalidInput(
                "result is no longer held and eligible",
            ));
        }
        let prior: Option<i64> =
            sqlx::query_scalar("SELECT number FROM delivery_pull_requests WHERE task_id=$1")
                .bind(id.task_id)
                .fetch_optional(&mut *tx)
                .await?;
        let pending: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM retained_pull_request_openings WHERE task_id=$1 AND response IS NULL)")
            .bind(id.task_id).fetch_one(&mut *tx).await?;
        let published = publication::published_result(
            &mut tx,
            id.report_id,
            publication::PublicationRead::AtTarget(target),
        )
        .await?
        .is_some();
        let reason = if !published {
            Some("result_not_published")
        } else if pending {
            Some("pull_request_opening_pending")
        } else if let Some(number) = prior.and_then(|n| u64::try_from(n).ok()) {
            delivery.fresh_refusal(target, id, number, opening).await?
        } else {
            Some("no_recorded_pull_request")
        };
        let (title, body) = pull_request_text(pool, id.task_id, Some(id.report_id), None).await?;
        let prepared = json!({"previous_pull_request":prior,"title":title,"body":body});
        let response = reason
            .map(|reason| json!({"operation_id":operation,"state":"refused","reason":reason}));
        sqlx::query("INSERT INTO retained_pull_request_openings(operation_id,task_id,report_id,request,prepared,response) VALUES($1,$2,$3,$4,$5,$6)")
            .bind(operation).bind(id.task_id).bind(id.report_id).bind(&request).bind(&prepared).bind(&response)
            .execute(&mut *tx).await?;
        tx.commit().await?;
        if let Some(response) = response {
            return Ok(response);
        }
        tx = pool.begin().await?;
        task.lock(&mut tx).await?;
        prepared
    };
    // Another replay may have completed while this call reacquired the lock.
    if let Some(response) = sqlx::query_scalar::<_, Option<Value>>(
        "SELECT response FROM retained_pull_request_openings WHERE operation_id=$1",
    )
    .bind(operation)
    .fetch_one(&mut *tx)
    .await?
    {
        return Ok(response);
    }
    // Revalidate the retained head even on recovery; never mutate a newer result.
    if task.revision(&mut tx).await?.result_id != Some(id.report_id) {
        return Err(DeliveryError::InvalidInput(
            "result is no longer held and eligible",
        ));
    }
    // The intent was committed before the forge mutation. Recheck after that
    // gap, including retries, so target integration cannot open a redundant PR.
    if let Some(reason) = delivery.fresh_head_refusal(target, id).await? {
        let response = json!({"operation_id":operation,"state":"refused","reason":reason});
        sqlx::query("UPDATE retained_pull_request_openings SET response=$2 WHERE operation_id=$1")
            .bind(operation)
            .bind(&response)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        return Ok(response);
    }
    let pr = delivery
        .github
        .open_fresh_or_find(
            operation,
            &target.github,
            (&task_branch(id.task_id), &target.default_branch),
            (
                prepared["title"].as_str().unwrap_or("AQ retained result"),
                prepared["body"].as_str().unwrap_or(""),
            ),
        )
        .await;
    let pr = match pr {
        Ok(pr) => pr,
        Err(crate::github::GitHubApiError::InvalidInput("open_pull_request_exists")) => {
            let response = json!({"operation_id":operation,"state":"refused","reason":"open_pull_request_exists"});
            sqlx::query(
                "UPDATE retained_pull_request_openings SET response=$2 WHERE operation_id=$1",
            )
            .bind(operation)
            .bind(&response)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            return Ok(response);
        }
        Err(error) => return Err(DeliveryError::forge(&error)),
    };
    if pr.head_sha != id.head || pr.base_branch != target.default_branch {
        return Err(DeliveryError::InvalidInput(
            "fresh_pull_request_revision_differs",
        ));
    }
    if pr.state != PullRequestState::Open {
        let response = json!({"operation_id":operation,"state":"refused",
            "reason":"fresh_pull_request_closed","number":pr.number,"url":pr.url});
        sqlx::query("UPDATE retained_pull_request_openings SET response=$2 WHERE operation_id=$1")
            .bind(operation)
            .bind(&response)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        return Ok(response);
    }
    sqlx::query("UPDATE delivery_pull_requests SET number=$2,url=$3,state='open',mergeable='unknown',checks_state='none',checks_failed='[]',checks_head=NULL,checks_log_head=NULL,checks_log_tail=NULL,checks_draft=FALSE,updated_at_ms=$4 WHERE task_id=$1")
        .bind(id.task_id).bind(i64::try_from(pr.number).map_err(|_| DeliveryError::InvalidInput("pull request number"))?)
        .bind(&pr.url).bind(now_ms).execute(&mut *tx).await?;
    let cleared = sqlx::query("DELETE FROM delivery_decisions WHERE result_id=$1 AND task_id=$2 AND decision='held' AND reason='pull_request_closed'")
        .bind(id.report_id).bind(id.task_id).execute(&mut *tx).await?.rows_affected() > 0;
    let response = json!({"operation_id":operation,"state":"opened","number":pr.number,"url":pr.url,
        "head":id.head,"previous_pull_request":prepared["previous_pull_request"],"hold_cleared":cleared});
    sqlx::query("UPDATE retained_pull_request_openings SET response=$2 WHERE operation_id=$1")
        .bind(operation)
        .bind(&response)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(response)
}
