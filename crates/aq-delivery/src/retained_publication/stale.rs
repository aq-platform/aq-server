//! Stale publication fences (task 95309e37). Once the exact retained result
//! commit is published, a marker of the publication fence that cannot carry a
//! push any more must not hold delivery: a publication request no dispatch
//! consumed (it names no publication operation), or another `branch.publish`
//! of the same result and head that the published one supersedes. Each such
//! marker is resolved once, with an immutable audit record
//! (`retained_publication_stale_markers`), and the fence then ignores it.
//! Nothing is pushed, dispatched, created or removed: the claim, the attempt,
//! the requests and the publications stay as they are. Every other marker,
//! such as a publication still running for a result that is not yet published
//! or a pull request operation, keeps the fence.
use super::active_markers;
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool, Row};
use uuid::Uuid;

/// The marker is not a publication operation: an unconsumed request.
pub const NO_PUBLICATION: &str = "no_publication";
/// The marker is a publication of the same result and head as the published one.
pub const SUPERSEDED: &str = "superseded_by_published";
/// A remaining marker no delivery pass looked at for this long is reported
/// by recovery as a stall.
pub const UNOBSERVED_MS: i64 = 15 * 60 * 1000;
/// The most stalled results one recovery report names.
pub const STALLS_LISTED: usize = 8;
/// The most held results one recovery pass looks at.
const RESULTS_CHECKED: i64 = 200;

/// The publication that proves `{report}` published at its exact retained
/// head: the host's own completed `branch.publish` of that head, or a
/// recovered publisher receipt of it. `{report}` is an SQL expression.
fn published(report: &str) -> String {
    format!(
        "SELECT publication.operation_id,p.head FROM delivery_pushed_results p
         CROSS JOIN LATERAL (
           SELECT o.operation_id,o.completed_at_ms AS at FROM playbook_host_operations o
           WHERE o.command_name='branch.publish' AND o.status='published'
             AND o.request#>>'{{result_ready,result_id}}'=p.report_id::text
             AND o.request#>>'{{result_ready,attempt_id}}'=p.attempt_id::text
             AND o.request->>'result_head'=p.head AND o.output->>'head'=p.head
           UNION ALL
           SELECT r.publication_operation_id,(extract(epoch FROM r.recorded_at)*1000)::bigint
           FROM retained_publication_recoveries r
           WHERE r.report_id=p.report_id AND r.evidence#>>'{{identity,head}}'=p.head
             AND r.evidence#>>'{{observation,state}}'='published'
         ) publication
         WHERE p.report_id={report} AND p.head IS NOT NULL
         ORDER BY publication.at NULLS LAST,publication.operation_id LIMIT 1"
    )
}

/// The publication operation and head that prove `report` published at its
/// exact retained head, if any.
pub async fn exact_publication(
    db: &mut PgConnection,
    report: Uuid,
) -> sqlx::Result<Option<(Uuid, String)>> {
    sqlx::query_as(&published("$1"))
        .bind(report)
        .fetch_optional(db)
        .await
}

/// Resolves every stale marker of `report`'s publication fence and returns
/// the audit evidence recorded now (nothing when none was stale). Call it
/// under the result's publication lock, as the fence's readers do.
pub async fn resolve(db: &mut PgConnection, report: Uuid) -> sqlx::Result<Vec<Value>> {
    let Some((publication, head)) = exact_publication(&mut *db, report).await? else {
        return Ok(Vec::new());
    };
    let markers = sqlx::query(&format!(
        "SELECT active.operation_id AS marker,o.command_name,o.status,o.request->>'result_head' AS head,
           q.operation_id IS NOT NULL AS request,q.publication_operation_id,
           EXISTS(SELECT 1 FROM retained_publication_dispatches d WHERE d.operation_id=active.operation_id) AS dispatch
         FROM ({}) active
         LEFT JOIN playbook_host_operations o ON o.operation_id=active.operation_id
         LEFT JOIN retained_publication_redispatch_requests q ON q.operation_id=active.operation_id
         WHERE NOT EXISTS(SELECT 1 FROM retained_publication_stale_markers s WHERE s.marker_id=active.operation_id)
         ORDER BY active.operation_id",
        active_markers()
    ))
    .bind(report)
    .bind(None::<Uuid>)
    .fetch_all(&mut *db)
    .await?;
    let mut resolved = Vec::new();
    for row in markers {
        let marker: Uuid = row.get("marker");
        let command: Option<String> = row.get("command_name");
        let status: Option<String> = row.get("status");
        let marker_head: Option<String> = row.get("head");
        let reason = match command.as_deref() {
            None => NO_PUBLICATION,
            Some("branch.publish")
                if marker != publication
                    && status.as_deref() == Some("running")
                    && marker_head.as_deref() == Some(head.as_str()) =>
            {
                SUPERSEDED
            }
            Some(_) => continue,
        };
        let kind = match (command.as_deref(), row.get::<bool, _>("request")) {
            (Some(command), _) => command,
            (None, true) => "publication_request",
            (None, false) => "unknown",
        };
        let evidence = json!({
            "marker_id": marker, "report_id": report, "reason": reason,
            "published_operation_id": publication, "head": head,
            "marker": {
                "kind": kind, "status": status, "head": marker_head,
                "publication_operation_id": row.get::<Option<Uuid>, _>("publication_operation_id"),
                "dispatch": row.get::<bool, _>("dispatch"),
            },
        });
        let inserted = sqlx::query(
            "INSERT INTO retained_publication_stale_markers(marker_id,report_id,published_operation_id,reason,evidence,recorded_at_ms)
             VALUES($1,$2,$3,$4,$5,(extract(epoch FROM clock_timestamp())*1000)::bigint)
             ON CONFLICT (marker_id) DO NOTHING",
        )
        .bind(marker)
        .bind(report)
        .bind(publication)
        .bind(reason)
        .bind(&evidence)
        .execute(&mut *db)
        .await?
        .rows_affected()
            == 1;
        if inserted {
            tracing::info!(target: "aq_delivery_dispatch", %report, %marker, %publication, reason,
                "resolved a stale publication fence of a published result; nothing pushed");
            resolved.push(evidence);
        }
    }
    Ok(resolved)
}

/// What one recovery pass over held, undecided, published results did.
#[derive(Debug, Default)]
pub struct Recovery {
    /// Held results with a published exact head and no delivery decision.
    pub checked: usize,
    /// Audit evidence of each marker resolved by this pass.
    pub resolved: Vec<Value>,
    /// Results whose fence a marker still holds that no delivery pass looked
    /// at for [`UNOBSERVED_MS`], or that is no operation: task, result and
    /// marker IDs (at most [`STALLS_LISTED`]).
    pub unresolved: Vec<Value>,
    /// How many such results there are.
    pub unresolved_count: usize,
}

/// Resolves the stale publication fences of held, undecided results whose
/// exact head is published, of `project` only when given, and reports the
/// results such a fence still stalls. Each result is handled in its own
/// transaction under its publication lock. Never pushes or dispatches.
pub async fn recover(pool: &PgPool, project: Option<Uuid>, now_ms: i64) -> sqlx::Result<Recovery> {
    let results: Vec<(Uuid, Uuid, Uuid, Option<String>)> = sqlx::query_as(&format!(
        "SELECT h.report_id,a.task_id,a.attempt_id,l.execution_spec#>>'{{lifecycle,project_id}}'
         FROM execution_attempts a JOIN profiled_result_heads h USING(attempt_id)
         JOIN profiled_launches l USING(attempt_id)
         WHERE a.holds_task
           AND NOT EXISTS(SELECT 1 FROM delivery_decisions d WHERE d.result_id=h.report_id)
           AND ($1::uuid IS NULL OR l.execution_spec#>>'{{lifecycle,project_id}}'=$1::text)
           AND EXISTS({})
         ORDER BY h.report_id LIMIT $2",
        published("h.report_id")
    ))
    .bind(project)
    .bind(RESULTS_CHECKED)
    .fetch_all(pool)
    .await?;
    let mut recovery = Recovery {
        checked: results.len(),
        ..Recovery::default()
    };
    for (report, task, attempt, project) in results {
        let mut tx = pool.begin().await?;
        super::lock_publication(&mut tx, report).await?;
        recovery.resolved.extend(resolve(&mut tx, report).await?);
        let marker = super::in_flight_operation(&mut tx, report, None).await?;
        let stalled = match marker {
            Some(marker) => stall(&mut tx, marker, now_ms).await?,
            None => None,
        };
        if let (Some(marker), Some((command, status))) = (marker, stalled) {
            recovery.unresolved_count += 1;
            if recovery.unresolved.len() < STALLS_LISTED {
                let reason = super::in_flight_reason(&mut tx, marker).await?;
                recovery.unresolved.push(json!({
                    "kind": "delivery_publication_fence",
                    "task": task, "result": report, "attempt": attempt, "project": project,
                    "marker": marker, "command": command, "status": status,
                    "reason": reason,
                }));
            }
        }
        tx.commit().await?;
    }
    Ok(recovery)
}

/// The command and status of `marker` when it stalls a published result: it
/// is no operation, or no delivery pass looked at it for [`UNOBSERVED_MS`].
async fn stall(
    db: &mut PgConnection,
    marker: Uuid,
    now_ms: i64,
) -> sqlx::Result<Option<(Option<String>, Option<String>)>> {
    let row: Option<(String, String, i64)> = sqlx::query_as(
        "SELECT command_name,status,COALESCE(observed_at_ms,created_at_ms)
         FROM playbook_host_operations WHERE operation_id=$1",
    )
    .bind(marker)
    .fetch_optional(db)
    .await?;
    Ok(match row {
        None => Some((None, None)),
        Some((command, status, seen)) if now_ms.saturating_sub(seen) >= UNOBSERVED_MS => {
            Some((Some(command), Some(status)))
        }
        Some(_) => None,
    })
}
