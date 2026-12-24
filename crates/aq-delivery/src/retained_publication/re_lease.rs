//! `result.publication.re_lease` (task 384d1ac2). A retained result held on
//! `publish_conflict` stays held while its recorded lease names a head the
//! forge branch has left: `result.publication.redispatch` pushes again only
//! under that lease, and reconciliation proves nothing. Observed on task
//! 27ccd63b: the lease named 44056beb, the forge branch was at 727a9dc7, and
//! the retained head 18f8fa48 is only in central aq-git.
//!
//! This command reads the forge branch head now, verifies in central aq-git
//! that the retained head strictly descends from it, records that head as the
//! result's new lease ([`LEASES`], before Git is called), and publishes the
//! exact retained commit as a fast-forward of it. It never forces: aq-git's
//! publication carries no `update: replace`, so a remote that moved, or one
//! that is not in the retained head's history, is refused. Nothing else is
//! changed: the hold stays, and delivery's own recheck of a
//! `publish_conflict` hold resumes the result once the receipt is recorded.
use super::{Identity, exact_published, in_flight, lock_publication};
use crate::{
    DeliveryError,
    commands::{Delivery, DeliveryTarget, RefPublication, task_branch},
};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

type Result<T> = std::result::Result<T, DeliveryError>;

/// The table of recorded leases, one per command operation.
pub const LEASES: &str = "retained_publication_leases";
/// The delivery hold this command recovers.
pub const HOLD: &str = "publish_conflict";

/// The retained head does not descend from the forge branch head (or central
/// aq-git does not have that head, so it is in no retained history).
pub const NOT_DESCENDANT: &str = "retained_head_not_descendant";
/// The forge has no task branch to fast-forward.
pub const FORGE_BRANCH_ABSENT: &str = "forge_branch_absent";
/// The forge branch is already at the retained head: nothing to publish.
pub const FORGE_AT_RESULT: &str = "forge_branch_at_result";
/// The forge branch moved after it was observed: the recorded lease no longer holds.
pub const FORGE_MOVED: &str = "forge_branch_moved";
/// aq-git or the forge refused the update as not a fast-forward.
pub const NOT_FAST_FORWARD: &str = "not_fast_forward";

/// Re-lease and publish one exact retained result. Repeating `operation`
/// replays its receipt, or resumes its push under the lease it recorded;
/// another identity or actor for the same operation conflicts.
pub async fn re_lease(
    pool: &PgPool,
    delivery: &Delivery,
    target: &DeliveryTarget,
    identity: &Identity,
    operation: Uuid,
    actor: Uuid,
) -> Result<Value> {
    if operation.is_nil() {
        return Err(DeliveryError::InvalidInput(
            "re-lease needs its own operation ID",
        ));
    }
    let recorded = super::identity(
        &mut *pool.acquire().await?,
        identity.project_id,
        identity.report_id,
        &identity.revision,
        identity.repository_id,
    )
    .await?;
    if recorded != *identity || !target_matches(identity, target) {
        return Err(DeliveryError::InvalidInput("retained identity differs"));
    }
    if let Some(stored) = stored(pool, operation).await? {
        if stored["identity"] != json!(identity) || stored["actor_id"] != json!(actor) {
            return Err(DeliveryError::IdempotencyConflict);
        }
        if let Some(receipt) = published(pool, operation).await? {
            return Ok(receipt);
        }
        let lease = stored["lease"]
            .as_str()
            .ok_or(DeliveryError::Protocol)?
            .to_owned();
        return publish(
            pool,
            delivery,
            target,
            identity,
            (operation, stored),
            &lease,
        )
        .await;
    }
    // Forge and aq-git reads first, outside any lock.
    let refused = |reason, forge_head: Option<&str>| DeliveryError::LeaseRefused {
        reason,
        forge_head: forge_head.map(str::to_owned),
        result_head: identity.head.clone(),
    };
    let observed = delivery
        .observe_task_branch(target, identity.task_id)
        .await
        .map_err(|()| DeliveryError::Forge {
            class: "unavailable",
            reason: "the forge task branch could not be read".into(),
        })?;
    let Some(lease) = observed else {
        return Err(refused(FORGE_BRANCH_ABSENT, None));
    };
    if lease == identity.head {
        return Err(refused(FORGE_AT_RESULT, Some(&lease)));
    }
    match delivery
        .git_port()
        .contains(&target.git, &lease, &identity.head)
        .await
    {
        Ok(true) => {}
        Ok(false) => return Err(refused(NOT_DESCENDANT, Some(&lease))),
        Err(e) if matches!(e.code.as_str(), "object_unavailable" | "object_missing") => {
            return Err(refused(NOT_DESCENDANT, Some(&lease)));
        }
        Err(e) if e.code == "protocol" => return Err(DeliveryError::Protocol),
        Err(_) => return Err(DeliveryError::Transport),
    }
    let receipt = record(pool, identity, (operation, actor), &lease).await?;
    publish(
        pool,
        delivery,
        target,
        identity,
        (operation, receipt),
        &lease,
    )
    .await
}

fn target_matches(identity: &Identity, target: &DeliveryTarget) -> bool {
    target.git.repository_id == identity.repository_id
        && target.git.binding_generation == identity.binding_generation
}

async fn stored(pool: &PgPool, operation: Uuid) -> Result<Option<Value>> {
    Ok(
        sqlx::query_scalar("SELECT request FROM retained_publication_leases WHERE operation_id=$1")
            .bind(operation)
            .fetch_optional(pool)
            .await?,
    )
}

async fn published(pool: &PgPool, operation: Uuid) -> Result<Option<Value>> {
    let row: Option<(Value, String)> = sqlx::query_as(
        "SELECT l.request,r.head FROM retained_publication_leases l
         JOIN retained_publication_lease_receipts r USING(operation_id) WHERE l.operation_id=$1",
    )
    .bind(operation)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|(mut receipt, head)| {
        receipt["state"] = json!("published");
        receipt["published_head"] = json!(head);
        receipt
    }))
}

/// Checks the hold and the fence under the attempt and publication locks, and
/// commits the new lease before Git is called.
async fn record(
    pool: &PgPool,
    identity: &Identity,
    (operation, actor): (Uuid, Uuid),
    lease: &str,
) -> Result<Value> {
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
    if eligible != Some(true) {
        return Err(DeliveryError::InvalidInput(
            "result is no longer held and eligible",
        ));
    }
    let held: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM delivery_decisions
         WHERE result_id=$1 AND task_id=$2 AND decision='held' AND reason=$3)",
    )
    .bind(identity.report_id)
    .bind(identity.task_id)
    .bind(HOLD)
    .fetch_one(&mut *tx)
    .await?;
    if !held {
        return Err(DeliveryError::InvalidInput(
            "result is not held on a publication conflict",
        ));
    }
    if exact_published(&mut tx, identity.report_id, &identity.head).await? {
        return Err(DeliveryError::InvalidInput(
            "the exact result is already published",
        ));
    }
    if in_flight(&mut tx, identity.report_id, None).await? {
        return Err(DeliveryError::InvalidInput(
            "a publication of this result is still in flight",
        ));
    }
    let previous = crate::commands::published_head(&mut *tx, identity.task_id).await?;
    let receipt = json!({"operation_id":operation,"state":"leased","identity":identity,
        "actor_id":actor,"target_ref":task_branch(identity.task_id),"previous_lease":previous,
        "lease":lease,"head":identity.head,"update":"fast_forward"});
    let inserted = sqlx::query(
        "INSERT INTO retained_publication_leases(operation_id,report_id,task_id,actor_id,lease,head,request)
         VALUES($1,$2,$3,$4,$5,$6,$7) ON CONFLICT DO NOTHING",
    )
    .bind(operation)
    .bind(identity.report_id)
    .bind(identity.task_id)
    .bind(actor)
    .bind(lease)
    .bind(&identity.head)
    .bind(&receipt)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        == 1;
    if !inserted {
        return Err(DeliveryError::IdempotencyConflict);
    }
    tx.commit().await?;
    tracing::info!(target: "aq_delivery_dispatch", result = %identity.report_id, %operation,
        lease, head = %identity.head, "recorded a fast-forward publication lease on the forge branch head");
    Ok(receipt)
}

/// The fast-forward push under the recorded lease, and its receipt.
async fn publish(
    pool: &PgPool,
    delivery: &Delivery,
    target: &DeliveryTarget,
    identity: &Identity,
    (operation, receipt): (Uuid, Value),
    lease: &str,
) -> Result<Value> {
    let refused = |reason| DeliveryError::LeaseRefused {
        reason,
        forge_head: Some(lease.to_owned()),
        result_head: identity.head.clone(),
    };
    identity
        .prepare_source(delivery, target)
        .await
        .map_err(|step| match step {
            crate::commands::Step::Done(_) => {
                DeliveryError::InvalidInput("the retained source is unavailable")
            }
            crate::commands::Step::Retry(_) => DeliveryError::Transport,
        })?;
    let pushed = delivery
        .git_port()
        .publish_fast_forward(
            operation,
            &target.git,
            &task_branch(identity.task_id),
            lease,
            &identity.head,
            identity.candidate(),
        )
        .await;
    let head = match pushed {
        Ok(RefPublication::Published { head }) if head == identity.head => head,
        Ok(RefPublication::Published { .. }) => return Err(DeliveryError::Protocol),
        Ok(RefPublication::Moved) => return Err(refused(FORGE_MOVED)),
        Ok(RefPublication::NoRef) => {
            return Err(DeliveryError::InvalidInput(
                "central aq-git has no task branch at the retained head",
            ));
        }
        Err(e) if e.code == "rejected" => return Err(refused(NOT_FAST_FORWARD)),
        Err(e) if e.code == "protocol" => return Err(DeliveryError::Protocol),
        Err(_) => return Err(DeliveryError::Transport),
    };
    sqlx::query(
        "INSERT INTO retained_publication_lease_receipts(operation_id,report_id,task_id,head)
         VALUES($1,$2,$3,$4) ON CONFLICT DO NOTHING",
    )
    .bind(operation)
    .bind(identity.report_id)
    .bind(identity.task_id)
    .bind(&head)
    .execute(pool)
    .await?;
    tracing::info!(target: "aq_delivery_dispatch", result = %identity.report_id, %operation,
        lease, %head, "published a retained result as a fast-forward of the forge branch head");
    let mut receipt = receipt;
    receipt["state"] = json!("published");
    receipt["published_head"] = json!(head);
    Ok(receipt)
}
