//! Task 20618c9d: a pause that waits for a pull request's merge, and `task.resume`, read the
//! merge on the forge when delivery has recorded none. Task 312c8c59 was paused until its own
//! PR #1149 merged. The merge queue merged it, but no delivery operation was left to observe the
//! merge, so the pause never ended. `task.resume` then offered a duplicate attempt for the
//! merged work, and the released attempt could no longer be settled from the merge.
//!
//! When the task's retained result is the exact merged head of its task branch's pull request,
//! the merge is recorded for that result as `result.delivery.merged` records it, under the same
//! fences, and the result settles through delivery's recorded-merge settlement
//! ([`settle_recorded_merge`]) once the pause has ended. A recorded merge also keeps the result
//! held against replacement, so nothing offers the merged work again.
use crate::{
    AppState,
    error::{AppError, db},
    playbooks::host_adapters::{DeliveryOps, ServerDelivery, ServerSettlement},
};
use aq_delivery::{
    DeliveryError,
    commands::{Delivery, DeliveryTarget},
    diff_patch::{Patch, PatchError},
    external_merge::{self, Claim, Fit, Lineage, Verdict},
    retained_publication::{self, Identity},
};
use aq_playbook_domain::{
    delivery_decisions::settle_recorded_merge,
    delivery_store::external_replays::{self, Eligibility},
};
use serde_json::Value;
use uuid::Uuid;

/// The actor AQ's own merge receipts name: AQ observed the merge, no person reported it.
fn actor() -> Uuid {
    Uuid::new_v5(&Uuid::NAMESPACE_OID, b"aq.hold-ends.merged")
}

fn unavailable(error: DeliveryError) -> AppError {
    AppError::UpdatesUnavailable(format!("the forge could not be read: {error}"))
}

/// Only the exact retained head is accepted, which needs no central Git proof.
struct ExactOnly;
#[async_trait::async_trait]
impl Lineage for ExactOnly {
    async fn contains(&self, _: &str, _: &str) -> Result<bool, DeliveryError> {
        Err(DeliveryError::InvalidInput(
            "only an exact merge is observed",
        ))
    }
    async fn patch(&self, _: &str, _: &str) -> Result<Patch, PatchError> {
        Err(PatchError::Unsupported)
    }
}

/// The forge commands and the project's delivery target; None where delivery is not configured.
async fn forge(
    state: &AppState,
    project: Uuid,
) -> Result<Option<(Delivery, DeliveryTarget)>, AppError> {
    let delivery = ServerDelivery::new(state.clone());
    let Some(target) = delivery.target(project).await.map_err(|_| AppError::Busy)? else {
        return Ok(None);
    };
    Ok(delivery.commands().await.map(|commands| (commands, target)))
}

/// The Git-granted result the attempt holding `task` retains, if there is exactly one.
async fn retained(
    state: &AppState,
    project: Uuid,
    task: Uuid,
) -> Result<Option<Identity>, AppError> {
    let mut conn = state.store.pool.acquire().await.map_err(db)?;
    let rows: Vec<(Uuid, String, Uuid)> = sqlx::query_as(
        "SELECT h.report_id,r.report_digest,g.repository_id FROM execution_attempts a
         JOIN profiled_result_heads h USING(attempt_id)
         JOIN profiled_result_reports r ON r.report_id=h.report_id AND r.attempt_id=a.attempt_id
         JOIN delivery_git_grants g ON g.attempt_id=a.attempt_id
         WHERE a.task_id=$1 AND a.holds_task LIMIT 2",
    )
    .bind(task)
    .fetch_all(&mut *conn)
    .await
    .map_err(db)?;
    let [(report, revision, repository)] = rows.as_slice() else {
        return Ok(None);
    };
    match retained_publication::identity(&mut conn, project, *report, revision, *repository).await {
        Ok(id) => Ok(Some(id)),
        Err(DeliveryError::InvalidInput(_)) => Ok(None),
        Err(_) => Err(AppError::Busy),
    }
}

/// The pull request of the merge delivery recorded for exactly `id`'s retained head.
async fn recorded(state: &AppState, id: &Identity) -> Result<Option<u64>, AppError> {
    let number: Option<i64> = sqlx::query_scalar(
        "SELECT pull_request FROM delivery_merge_evidence
         WHERE result_id=$1 AND task_id=$2 AND expected_head_sha=$3
         ORDER BY observed_at_ms,operation_id LIMIT 1",
    )
    .bind(id.report_id)
    .bind(id.task_id)
    .bind(&id.head)
    .fetch_optional(&state.store.pool)
    .await
    .map_err(db)?;
    Ok(number.and_then(|n| u64::try_from(n).ok()))
}

/// Records the merge of `task`'s retained result when the forge shows its task branch's pull
/// request (pull request `number`, when one is named) merged into the protected base at exactly
/// the retained head. Returns the merged pull request, recorded now or before; None when the
/// result is not merged that way or cannot take the record (it already has a delivery decision,
/// its attempt no longer holds the task, its repository binding moved).
pub(super) async fn record(
    state: &AppState,
    project: Uuid,
    task: Uuid,
    number: Option<u64>,
) -> Result<Option<u64>, AppError> {
    let Some(id) = retained(state, project, task).await? else {
        return Ok(None);
    };
    if let Some(merged) = recorded(state, &id).await? {
        return Ok(number.is_none_or(|n| n == merged).then_some(merged));
    }
    let Some((delivery, target)) = forge(state, project).await? else {
        return Ok(None);
    };
    if target.git.repository_id != id.repository_id
        || target.git.binding_generation != id.binding_generation
    {
        return Ok(None);
    }
    let claim = Claim {
        identity: &id,
        source_base: None,
        synced_main: None,
        pull_request: None,
    };
    let merged = match external_merge::verify(&delivery, &target, &claim, &ExactOnly).await {
        Ok(Verdict::Merged(m))
            if m.fit == Fit::Exact
                && m.pull_request_head == id.head
                && number.is_none_or(|n| n == m.pull_request) =>
        {
            m
        }
        Ok(_) | Err(DeliveryError::InvalidInput(_)) => return Ok(None),
        Err(error) => return Err(unavailable(error)),
    };
    // The fences of `result.delivery.merged`: the result, its settlement and its attempt.
    let mut tx = state.store.pool.begin().await.map_err(db)?;
    crate::profiled_execution::results::load_locked(state, &mut tx, id.report_id).await?;
    aq_profiled_state::result_reads::lock_settlement(&mut tx, id.report_id)
        .await
        .map_err(db)?;
    if let Eligibility::Refused(why) = external_replays::eligibility(&mut tx, &id)
        .await
        .map_err(db)?
    {
        tracing::info!(%task, result = %id.report_id, why, "merged result not recorded");
        return Ok(None);
    }
    let now = (state.clock)().timestamp_millis();
    let operation = Uuid::new_v5(
        &task,
        format!("aq.merge-observed/{}", id.report_id).as_bytes(),
    );
    let receipt =
        match external_merge::record(&mut tx, (&target, &id), (operation, actor()), &merged, now)
            .await
        {
            Ok(receipt) => receipt,
            Err(DeliveryError::InvalidInput(why)) => {
                tracing::info!(%task, result = %id.report_id, why, "merged result not recorded");
                return Ok(None);
            }
            Err(error) => return Err(unavailable(error)),
        };
    let operation: Uuid =
        serde_json::from_value(receipt["operation_id"].clone()).map_err(|_| AppError::Internal)?;
    // Delivery replays the recorded merge as for `result.delivery.merged`.
    external_replays::schedule(&mut tx, operation, now)
        .await
        .map_err(db)?;
    tx.commit().await.map_err(db)?;
    tracing::info!(%task, result = %id.report_id, pull_request = merged.pull_request,
        merge_sha = %merged.merge_sha, "AQ recorded the merge of a retained result");
    Ok(Some(merged.pull_request))
}

/// What a pause's merge `until` waits for, read on the forge when delivery recorded no merge:
/// the merge of the task's own retained result (recorded for it), or pull request
/// `pull_request` merged into the protected base. Its words once it has happened.
pub(super) async fn observed(
    state: &AppState,
    (project, task): (Uuid, Uuid),
    until: &Value,
) -> Result<Option<String>, AppError> {
    if until["on"] != "merge" {
        return Ok(None);
    }
    let number = until["pull_request"].as_u64();
    let own = until["task_id"]
        .as_str()
        .and_then(|t| t.parse::<Uuid>().ok())
        == Some(task);
    if number.is_none() && !own {
        return Ok(None);
    }
    let words = aq_machine_control::holds::until_words(until);
    if record(state, project, task, number).await?.is_some() {
        return Ok(Some(words));
    }
    let Some(number) = number else {
        return Ok(None);
    };
    let Some((delivery, target)) = forge(state, project).await? else {
        return Ok(None);
    };
    let merged = external_merge::pull_request_merged(&delivery, &target, number)
        .await
        .map_err(unavailable)?;
    Ok(merged.then_some(words))
}

/// Settles `task`'s retained result from its recorded merge, as delivery's reconciliation
/// does. The decision on the result afterwards; None when no merge of it is recorded.
pub(super) async fn settle(state: &AppState, project: Uuid, task: Uuid) -> Option<String> {
    let id = match retained(state, project, task).await {
        Ok(Some(id)) => id,
        Ok(None) => return None,
        Err(error) => {
            tracing::warn!(%task, ?error, "merged result not settled");
            return None;
        }
    };
    let port = ServerSettlement(state.clone());
    let now = (state.clock)().timestamp_millis();
    match settle_recorded_merge(&port, &state.store.pool, now, (task, id.report_id)).await {
        Ok(decision) => decision,
        Err(error) => {
            tracing::warn!(%task, %error, "merged result not settled yet");
            None
        }
    }
}
