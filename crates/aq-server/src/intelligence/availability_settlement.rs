//! Settle an uncertain `swarm.availability.set` by observing the switch.
//!
//! The switch is a compare-and-swap on its generation, and only the admitting
//! request ever executes the change. Once the generation is past the one the
//! request expected, the request can no longer apply. Every change keeps a
//! receipt row under its operation ID (`owner_availability_changes`), so the
//! request is confirmed if its receipt exists and a conflict if another
//! operation made the change out of the expected generation.
use super::availability_action::{SUBJECT, confirmed};
use crate::dashboard_api::actions::{
    ActionRequest, EntityRef, Operation, Outcome, canonical_digest,
};
use crate::dashboard_api::contract::Scope;
use sqlx::PgPool;
use std::collections::BTreeMap;
use uuid::Uuid;

/// Requests older than this many generations are not searched for.
const SEARCHED_GENERATIONS: u64 = 100_000;

pub(super) async fn settle(pool: &PgPool, op: &Operation) -> sqlx::Result<Option<Outcome>> {
    // One snapshot: a change committed after the generation read would carry its receipt.
    let (current, receipt): (Option<i64>, Option<i64>) = sqlx::query_as(
        "SELECT (SELECT generation FROM owner_availability),
                (SELECT max(generation) FROM owner_availability_changes WHERE operation_id=$1)",
    )
    .bind(op.operation_id)
    .fetch_one(pool)
    .await?;
    if let Some(generation) = receipt {
        return Ok(Some(confirmed(op.operation_id, generation as u64)));
    }
    let Some(current) = current.map(|g| g as u64) else {
        return Ok(None);
    };
    let lowest = current.saturating_sub(SEARCHED_GENERATIONS).max(1);
    let Some(expected) = expected_generation(
        op.operation_id,
        &op.scope,
        &op.request_digest,
        lowest..current,
    ) else {
        return Ok(None);
    };
    // The generation is past the expected one. Whoever changed it out of the
    // expected generation was the only change that could have applied there.
    let Some(writer) = writer_of(pool, op.operation_id, expected + 1).await? else {
        return Ok(None);
    };
    if writer == op.operation_id {
        return Ok(Some(confirmed(op.operation_id, expected + 1)));
    }
    Ok(Some(Outcome::conflict(BTreeMap::from([(
        "owner_availability".into(),
        current.to_string(),
    )]))))
}

/// The operation that wrote `generation`, from its receipt or, for a change
/// made before receipts were kept, from the journal: a confirmed request that
/// expected the previous generation and reports this one as its receipt.
async fn writer_of(pool: &PgPool, operation: Uuid, generation: u64) -> sqlx::Result<Option<Uuid>> {
    let writers: Vec<Uuid> = sqlx::query_scalar(
        "SELECT operation_id FROM owner_availability_changes WHERE generation=$1",
    )
    .bind(generation as i64)
    .fetch_all(pool)
    .await?;
    if let [writer] = writers[..] {
        return Ok(Some(writer));
    }
    if !writers.is_empty() {
        return Ok(None);
    }
    let receipt =
        serde_json::json!([{"type":"owner_availability","revision":generation.to_string()}]);
    let confirmed: Vec<(Uuid, serde_json::Value, String)> = sqlx::query_as(
        "SELECT operation_id,scope,request_digest FROM dashboard_operations
         WHERE kind='swarm.availability.set' AND disposition='confirmed' AND retired_at IS NULL
           AND operation_id<>$1 AND response->'receipt_refs' @> $2",
    )
    .bind(operation)
    .bind(receipt)
    .fetch_all(pool)
    .await?;
    let previous = generation - 1;
    Ok(confirmed.into_iter().find_map(|(id, scope, digest)| {
        let scope: Scope = serde_json::from_value(scope).ok()?;
        expected_generation(id, &scope, &digest, previous..previous + 1).map(|_| id)
    }))
}

/// The generation the retained request expected, recovered from its digest.
/// The journal keeps the digest of the canonical request, and a request
/// without a reason is fully determined by its operation ID, the requested
/// state and the expected generation. None when no candidate matches, for
/// example a request that gave a reason.
pub(super) fn expected_generation(
    operation: Uuid,
    scope: &Scope,
    digest: &str,
    generations: std::ops::Range<u64>,
) -> Option<u64> {
    generations.rev().find(|generation| {
        [true, false].into_iter().any(|available| {
            let request = ActionRequest {
                operation_id: operation,
                kind: "swarm.availability.set".into(),
                subject: EntityRef {
                    entity_type: SUBJECT.0.into(),
                    id: SUBJECT.1.into(),
                    revision: None,
                },
                expected_versions: BTreeMap::new(),
                reason: None,
                payload: serde_json::json!({
                    "operation_id": operation,
                    "available": available,
                    "expected_generation": generation.to_string(),
                }),
            };
            canonical_digest(&request, scope).is_ok_and(|d| d == digest)
        })
    })
}
