//! WS2: a slot attempt whose session host survived a worker restart, re-adopted
//! by the node's current boot. Held only while that boot is the node's current
//! one, so the record clears itself when the node starts again without it.
use sqlx::PgConnection;
use uuid::Uuid;

/// Records that `boot`, the node's current boot, re-adopted the live host of `attempt`.
pub async fn record(
    conn: &mut PgConnection,
    attempt: Uuid,
    node: Uuid,
    boot: Uuid,
    at_ms: u64,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO slot_readoptions(attempt_id,node_id,boot_id,readopted_at_ms) VALUES($1,$2,$3,$4) \
         ON CONFLICT(attempt_id) DO UPDATE SET boot_id=excluded.boot_id,readopted_at_ms=excluded.readopted_at_ms \
         WHERE slot_readoptions.node_id=excluded.node_id",
    )
    .bind(attempt)
    .bind(node)
    .bind(boot)
    .bind(at_ms as i64)
    .execute(conn)
    .await
    .map(drop)
}

/// The node's current boot when it re-adopted `attempt`: the node's latest
/// report says the host is alive and serves it from that boot.
pub async fn boot(
    conn: &mut PgConnection,
    node: Uuid,
    attempt: Uuid,
) -> sqlx::Result<Option<Uuid>> {
    sqlx::query_scalar(
        "SELECT r.boot_id FROM slot_readoptions r JOIN execution_nodes e USING(node_id) \
         WHERE r.attempt_id=$1 AND r.node_id=$2 AND e.state#>>'{identity,boot_id}'=r.boot_id::text",
    )
    .bind(attempt)
    .bind(node)
    .fetch_optional(conn)
    .await
}
