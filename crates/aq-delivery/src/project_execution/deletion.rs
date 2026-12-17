//! Read-only checks against retained execution, delivery and owner operation records.
use serde::Serialize;
use uuid::Uuid;
/// The ids a blocker names; its count is exact up to [`ROWS`].
const SAMPLE: usize = 16;
/// The rows a blocker query reads.
const ROWS: i64 = 1000;
/// One reason the project cannot be deleted yet.
#[derive(Serialize, Debug)]
pub struct Blocker {
    pub code: &'static str,
    /// How many, counted up to the bounded read.
    count: usize,
    /// The first ids, in order (attempts or operations); empty for `project_enabled`.
    ids: Vec<Uuid>,
}
impl Blocker {
    fn of(code: &'static str, ids: Vec<Uuid>) -> Option<Self> {
        (!ids.is_empty()).then(|| Self {
            code,
            count: ids.len(),
            ids: ids.into_iter().take(SAMPLE).collect(),
        })
    }
}

/// What keeps project `id` from being deleted now, in a fixed order.
pub async fn blockers(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    id: Uuid,
    enabled: bool,
) -> sqlx::Result<Vec<Blocker>> {
    let mut out = Vec::new();
    if enabled {
        out.push(Blocker {
            code: "project_enabled",
            count: 1,
            ids: Vec::new(),
        });
    }
    // Every attempt that holds a task of the project: live while it has not
    // stopped, held once it has; a result of a held attempt without a
    // delivery decision is a pending delivery.
    let rows: Vec<(Uuid, bool, bool)> = sqlx::query_as(
        "SELECT a.attempt_id,
           COALESCE(h.state#>>'{stop,kind}'='stopped',FALSE),
           EXISTS(SELECT 1 FROM profiled_result_heads r WHERE r.attempt_id=a.attempt_id
             AND NOT EXISTS(SELECT 1 FROM delivery_decisions d WHERE d.result_id=r.report_id))
         FROM execution_attempts a LEFT JOIN profiled_authority_hot h USING(attempt_id)
         WHERE a.holds_task AND (CASE WHEN a.kind='profiled_v1'
           THEN a.state#>>'{offer,manifest,bindings,project_id}'
           ELSE a.state#>>'{offer,spec,project_id}' END)=$1::uuid::text
         ORDER BY a.attempt_id LIMIT $2",
    )
    .bind(id)
    .bind(ROWS)
    .fetch_all(&mut **tx)
    .await?;
    let pick = |f: fn(&(Uuid, bool, bool)) -> bool| -> Vec<Uuid> {
        rows.iter().filter(|r| f(r)).map(|r| r.0).collect()
    };
    out.extend(Blocker::of("live_attempts", pick(|r| !r.1)));
    out.extend(Blocker::of("held_attempts", pick(|r| r.1)));
    out.extend(Blocker::of("pending_deliveries", pick(|r| r.2)));
    // Owner operations on the project whose outcome is not settled yet: a
    // task create still pending or unknown, or a dashboard action that is
    // pending or unknown and not acknowledged.
    let open: Vec<Uuid> = sqlx::query_scalar(
        "SELECT operation_id FROM (
           SELECT n.operation_id FROM human_graph_operations n
           WHERE n.project_id=$1 AND n.status->>'state' IN ('pending','unknown')
             AND NOT EXISTS(SELECT 1 FROM dashboard_operations d WHERE d.operation_id=n.operation_id)
           UNION
           SELECT d.operation_id FROM dashboard_operations d
           WHERE d.scope->>'project_id'=$1::uuid::text AND d.retired_at IS NULL
             AND d.disposition IN ('pending','unknown') AND d.acknowledged_at IS NULL
         ) open ORDER BY operation_id LIMIT $2",
    )
    .bind(id)
    .bind(ROWS)
    .fetch_all(&mut **tx)
    .await?;
    out.extend(Blocker::of("open_operations", open));
    Ok(out)
}
