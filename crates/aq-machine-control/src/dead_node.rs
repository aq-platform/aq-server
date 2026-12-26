//! Explicit global-supervisor recovery. All evidence and the receipt share the
//! revocation transaction; the caller authenticates and fences the supervisor.
use crate::{Error, lock_machine, revoke_machine};
use chrono::{DateTime, Duration, Utc};
use serde_json::json;
use sqlx::{PgConnection, Row};
use uuid::Uuid;

pub async fn revoke(
    tx: &mut PgConnection,
    machine: &str,
    actor: Uuid,
    operation: Uuid,
    now: DateTime<Utc>,
) -> Result<Vec<Uuid>, Error> {
    crate::bound(tx).await?;
    let prior: Option<(Uuid, String)> = sqlx::query_as(
        "SELECT actor_id,machine FROM dead_node_release_receipts WHERE operation_id=$1",
    )
    .bind(operation)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some((who, target)) = prior {
        return if who == actor && target == machine {
            Ok(Vec::new())
        } else {
            Err(Error::Refused("release_operation_conflict"))
        };
    }
    let node = machine
        .strip_prefix("node:")
        .map(|id| id.parse::<Uuid>().map_err(|_| Error::Invalid("machine")))
        .transpose()?;
    if node.is_none() {
        if !crate::valid_machine_key(machine) {
            return Err(Error::Invalid("machine"));
        }
        lock_machine(tx, machine).await?;
    }
    // FOR UPDATE drains credential checks before testing effects or releasing
    // anything. New checks cannot pass until commit, when the node is revoked.
    let rows = sqlx::query(
        "SELECT id,last_seen_at,revoked_at FROM nodes WHERE \
         ($1::uuid IS NOT NULL AND id=$1) OR ($1::uuid IS NULL AND machine_key=$2) \
         ORDER BY id FOR UPDATE",
    )
    .bind(node)
    .bind(machine)
    .fetch_all(&mut *tx)
    .await?;
    if rows.is_empty() {
        return Err(Error::NotFound);
    }
    let mut evidence = Vec::new();
    let mut nodes = Vec::new();
    for row in rows {
        let id: Uuid = row.try_get("id")?;
        let heartbeat: Option<DateTime<Utc>> = row.try_get("last_seen_at")?;
        let revoked: Option<DateTime<Utc>> = row.try_get("revoked_at")?;
        let heartbeat = heartbeat.ok_or(Error::Refused("heartbeat_missing"))?;
        if now.signed_duration_since(heartbeat) <= Duration::minutes(5) {
            return Err(Error::Refused("node_still_live"));
        }
        nodes.push(id);
        evidence.push(json!({"node_id":id,"heartbeat_at":heartbeat,
            "revoked_at":revoked.unwrap_or(now)}));
    }
    let held: Vec<Uuid> = sqlx::query_scalar(
        "SELECT attempt_id FROM execution_attempts WHERE node_id=ANY($1) AND holds_task \
         ORDER BY attempt_id FOR UPDATE",
    )
    .bind(&nodes)
    .fetch_all(&mut *tx)
    .await?;
    for attempt in &held {
        if crate::closed_launch::effects_present(tx, *attempt).await? {
            return Err(Error::Refused("unreconciled_effects"));
        }
        let unreconciled: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM profiled_settlement_evaluations WHERE attempt_id=$1 \
             AND disposition IN ('accepted','needs_reconciliation','stale')) \
             OR EXISTS(SELECT 1 FROM profiled_task_completions WHERE attempt_id=$1)",
        )
        .bind(attempt)
        .fetch_one(&mut *tx)
        .await?;
        if unreconciled {
            return Err(Error::Refused("unreconciled_effects"));
        }
        let source: Option<Uuid> = sqlx::query_scalar(
            "SELECT x.operation_id FROM profiled_launch_source_exports x \
             JOIN source_bases b ON b.attempt_id=x.attempt_id \
             AND b.profiled_export_operation_id=x.operation_id \
             JOIN profiled_source_exports e ON e.operation_id=x.operation_id \
             WHERE x.attempt_id=$1 AND e.state='verified' AND b.manifest IS NOT NULL \
             FOR SHARE OF e,b",
        )
        .bind(attempt)
        .fetch_optional(&mut *tx)
        .await?;
        if source.is_none() {
            return Err(Error::Refused("source_not_retained"));
        }
    }
    let revoked = revoke_machine(tx, machine, now).await?;
    // A prior owner revocation may have fenced the node but left its claim.
    crate::lost::release_revoked(tx, &nodes, now).await?;
    let remaining: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM execution_attempts WHERE attempt_id=ANY($1) AND holds_task)",
    )
    .bind(&held)
    .fetch_one(&mut *tx)
    .await?;
    if remaining {
        return Err(Error::Refused("attempt_not_releasable"));
    }
    sqlx::query(
        "INSERT INTO dead_node_release_receipts(operation_id,actor_id,machine,evidence,released_attempts,recorded_at) \
         VALUES($1,$2,$3,$4,$5,$6)",
    )
    .bind(operation)
    .bind(actor)
    .bind(machine)
    .bind(json!({"policy":"global_supervisor_explicit_revoke", "heartbeat_age_seconds_gt":300,
        "nodes":evidence,"proof":"node_revoked","source":"retained","effects":"quiescent"}))
    .bind(&held)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    Ok(revoked)
}
