//! DEP6 row retention. Each statement deletes at most `BATCH` rows; dependent
//! facts/receipts are removed before their parents. See docs/operations/row-retention.md
//! for the age, authority and idempotency predicates for every table.
pub mod observation_quota;
pub mod observation_sources;
pub mod source_config;
use sqlx::{PgPool, Row};
use std::{collections::BTreeMap, time::Duration};
use uuid::Uuid;

pub const BATCH: i64 = 512;
const DAY: i64 = 86_400_000;
pub const INTERVAL: Duration = Duration::from_secs(600);
pub type Report = BTreeMap<&'static str, u64>;

/// A genuinely new Graph observation. Errors and missing tasks retain all rows.
#[async_trait::async_trait]
pub trait TaskState: Send + Sync {
    /// The task's validated Graph node.
    async fn node(&self, workspace: Uuid, task: Uuid) -> anyhow::Result<serde_json::Value>;
    /// Completed, and neither deleted nor retired.
    async fn completed(&self, workspace: Uuid, task: Uuid) -> anyhow::Result<bool> {
        let n = self.node(workspace, task).await?;
        Ok(n["task_state"] == "completed" && n["deleted"] == false && n["retired"] == false)
    }
    /// No longer active work: closed (any state but active), retired or deleted.
    async fn closed(&self, workspace: Uuid, task: Uuid) -> anyhow::Result<bool> {
        let n = self.node(workspace, task).await?;
        Ok(n["task_state"] != "active" || n["deleted"] != false || n["retired"] != false)
    }
}

async fn refresh(pool: &PgPool, tasks: &dyn TaskState, now: i64, batch: i64) -> anyhow::Result<()> {
    discover(pool, batch).await?;
    let scopes: Vec<(Uuid, Uuid)> = sqlx::query_as("SELECT workspace_id,task_id FROM retention_tasks ORDER BY checked_at_ms,workspace_id,task_id LIMIT $1")
        .bind(batch).fetch_all(pool).await?;
    for (workspace, task) in scopes {
        let complete = tasks.completed(workspace, task).await.unwrap_or(false);
        // holds_task is released only by the execution/settlement owner. Status
        // also refuses uncertain/cancelling attempts, including a released fixture.
        sqlx::query(r#"UPDATE retention_tasks t SET checked_at_ms=$3,settled_since_ms=CASE
          WHEN $4 AND NOT EXISTS(SELECT 1 FROM execution_attempts e LEFT JOIN profiled_authority_hot h USING(attempt_id)
            WHERE e.task_id=t.task_id AND (e.holds_task OR COALESCE(h.state->>'status',e.state->>'status','unknown') NOT IN ('finished','declined','never_granted')))
          THEN COALESCE(settled_since_ms,$3) ELSE NULL END
          WHERE workspace_id=$1 AND task_id=$2"#)
          .bind(workspace).bind(task).bind(now).bind(complete).execute(pool).await?;
    }
    Ok(())
}

/// Page the source primary keys before projecting scopes. A LIMIT after UNION
/// only bounds writes: DISTINCT/sorting still reads the entire retained history.
/// Each source advances independently, including pages containing only known or
/// non-task scopes. Wrapping catches newly inserted random UUIDs behind the cursor.
async fn discover(pool: &PgPool, batch: i64) -> anyhow::Result<()> {
    for (source, key, projection) in [
        (
            "agent_launch_bindings",
            "attempt_id",
            "SELECT (p.binding->>'workspace_id')::uuid workspace_id,e.task_id FROM page p JOIN execution_attempts e USING(attempt_id)",
        ),
        (
            "profiled_launches",
            "attempt_id",
            "SELECT (p.execution_spec#>>'{task,workspace_id}')::uuid workspace_id,e.task_id FROM page p JOIN execution_attempts e USING(attempt_id)",
        ),
        (
            "mailbox_messages",
            "message_id",
            "SELECT (recipient->>'workspace_id')::uuid workspace_id,(recipient->>'task_id')::uuid task_id FROM page WHERE recipient->>'kind' IN ('task','session')",
        ),
    ] {
        let mut tx = pool.begin().await?;
        sqlx::query("SET LOCAL statement_timeout='500ms'")
            .execute(&mut *tx)
            .await?;
        sqlx::query("SET LOCAL lock_timeout='50ms'")
            .execute(&mut *tx)
            .await?;
        // SKIP LOCKED lets overlapping collectors yield rather than queue.
        let cursor: Option<Option<Uuid>> = sqlx::query_scalar(
            "SELECT after_id FROM retention_discovery WHERE source=$1 FOR UPDATE SKIP LOCKED",
        )
        .bind(source)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(cursor) = cursor else { continue };
        let query = format!(
            r#"WITH page AS MATERIALIZED (
          SELECT * FROM {source} WHERE {key}>=COALESCE($1,'00000000-0000-0000-0000-000000000000'::uuid)
          AND ($1::uuid IS NULL OR {key}<>$1) ORDER BY {key} LIMIT $2
        ), scopes AS ({projection}), inserted AS (
          INSERT INTO retention_tasks(workspace_id,task_id)
          SELECT DISTINCT workspace_id,task_id FROM scopes
          WHERE workspace_id IS NOT NULL AND task_id IS NOT NULL
          ON CONFLICT DO NOTHING
        ) SELECT {key} FROM page ORDER BY {key} DESC LIMIT 1"#
        );
        let last: Option<Uuid> = sqlx::query_scalar(&query)
            .bind(cursor)
            .bind(batch)
            .fetch_optional(&mut *tx)
            .await?;
        sqlx::query("UPDATE retention_discovery SET after_id=$2 WHERE source=$1")
            .bind(source)
            .bind(last)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
    }
    Ok(())
}

// $1 = this run's observation time, $2 = age cutoff, $3 = batch size.
// A scope checked by another run or a previous tick never authorizes a delete.
const ELIGIBLE: &str = r#"EXISTS(SELECT 1 FROM retention_tasks t WHERE t.task_id=e.task_id
 AND t.checked_at_ms=$1 AND t.settled_since_ms<$2)
 AND NOT EXISTS(SELECT 1 FROM execution_attempts a LEFT JOIN profiled_authority_hot h USING(attempt_id)
 WHERE a.task_id=e.task_id AND (a.holds_task OR COALESCE(h.state->>'status',a.state->>'status','unknown') NOT IN ('finished','declined','never_granted')))"#;

/// Retention takes a node's locks in ingestion's order and modes: the `nodes`
/// row FOR KEY SHARE, then the `observation_nodes` ledger FOR UPDATE, which
/// serializes the counters with ingestion (it reads fences under that lock).
/// Never `nodes` FOR UPDATE: that conflicts with every FOR KEY SHARE taker
/// (permit authentication and terminal relay uploads, `lock_current_node`) and
/// held through a batch it refused their requests with 503 overloaded.
async fn lock_observation_node(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    node: Uuid,
) -> sqlx::Result<()> {
    sqlx::query("SELECT id FROM nodes WHERE id=$1 FOR KEY SHARE")
        .bind(node)
        .execute(&mut **tx)
        .await?;
    sqlx::query("SELECT node_id FROM observation_nodes WHERE node_id=$1 FOR UPDATE")
        .bind(node)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Stable observation time and row limit for one retention sweep.
#[derive(Clone, Copy)]
struct Sweep<'a> {
    pool: &'a PgPool,
    now: i64,
    batch: i64,
}

impl Sweep<'_> {
    async fn statement(self, query: &str, cutoff: i64) -> anyhow::Result<u64> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET LOCAL statement_timeout='10s'")
            .execute(&mut *tx)
            .await?;
        sqlx::query("SET LOCAL aq.row_retention='on'")
            .execute(&mut *tx)
            .await?;
        let query = format!(
            "WITH retention_parameters AS (SELECT $1::bigint, $2::bigint, $3::bigint) {query}"
        );
        let n = sqlx::query(&query)
            .bind(self.now)
            .bind(cutoff)
            .bind(self.batch)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        tx.commit().await?;
        Ok(n)
    }
}

/// `[workers.heartbeat_log]`: each node keeps its newest `keep` heartbeat log
/// operations; one sweep deletes at most `delete_batch` older ones. Defaults
/// 256 and 4096 (more than 250 nodes add between two sweeps); both positive, no upper bound.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HeartbeatLog {
    pub keep: u64,
    pub delete_batch: u64,
}
impl Default for HeartbeatLog {
    fn default() -> Self {
        Self {
            keep: 256,
            delete_batch: 4096,
        }
    }
}
impl HeartbeatLog {
    /// `(keep, delete_batch)` as SQL bigints; `None` when either is zero or
    /// too large to bind.
    pub fn bounds(&self) -> Option<(i64, i64)> {
        let keep = i64::try_from(self.keep).ok()?;
        let batch = i64::try_from(self.delete_batch).ok()?;
        (keep > 0 && batch > 0).then_some((keep, batch))
    }
}

#[cfg(test)]
mod heartbeat_log_tests {
    use super::HeartbeatLog;
    #[test]
    fn the_heartbeat_log_keeps_256_and_deletes_4096_by_default_and_refuses_zero() {
        let parsed: HeartbeatLog = serde_json::from_str("{}").unwrap();
        assert_eq!(parsed.bounds(), Some((256, 4096)));
        let set: HeartbeatLog = serde_json::from_str(r#"{"keep":3,"delete_batch":1}"#).unwrap();
        assert_eq!(set.bounds(), Some((3, 1)));
        for (keep, delete_batch) in [(0, 1), (1, 0), (u64::MAX, 1)] {
            assert_eq!(HeartbeatLog { keep, delete_batch }.bounds(), None);
        }
        assert!(serde_json::from_str::<HeartbeatLog>(r#"{"batch":1}"#).is_err());
    }
}

/// The worker heartbeat log, `profiled_presence_operations` (architecture
/// 0006): keeps each node's newest `keep` operations and deletes at most
/// `delete_batch` older ones. Never deleted: an operation a head row names (the
/// node's accepted inventory, each lease's latest report) and one whose
/// receipt has not expired at `now`. An inventory of the node's current boot
/// is also kept while the node has an attempt that is not settled: a live
/// phase execution and a continuation read the inventory they were selected
/// against by its revision and digest (`presence::inventory_epoch_locked`).
///
/// The log is read for idempotent replay by operation id
/// (`presence::storage::{inventory, fact}` in aq-server). A repeat of a
/// deleted id finds no receipt and is judged as a new report: its sequence is
/// not above the one the node snapshot or the lease's head keeps, so it is
/// refused and never applied a second time.
pub async fn presence_operations(
    pool: &PgPool,
    now: i64,
    log: &HeartbeatLog,
) -> anyhow::Result<u64> {
    let (keep, batch) = log
        .bounds()
        .filter(|_| now > 0)
        .ok_or_else(|| anyhow::anyhow!("invalid heartbeat log bounds"))?;
    // $1 = now, $2 = keep per node, $3 = batch size.
    let query = r#"DELETE FROM profiled_presence_operations WHERE (node_id,operation_id) IN (
      SELECT r.node_id,r.operation_id FROM (
        SELECT o.node_id,o.operation_id,o.expires_at_ms,o.kind,o.boot_id,row_number() OVER (PARTITION BY o.node_id
          ORDER BY o.recorded_at_ms DESC,o.sequence DESC,o.operation_id DESC) AS newest
        FROM profiled_presence_operations o) r
      WHERE r.newest>$2 AND r.expires_at_ms<$1
      AND NOT EXISTS(SELECT 1 FROM profiled_inventory_semantic_heads h WHERE h.node_id=r.node_id AND h.operation_id=r.operation_id)
      AND NOT EXISTS(SELECT 1 FROM profiled_material_presence_heads h WHERE h.node_id=r.node_id AND h.operation_id=r.operation_id)
      AND NOT (r.kind='inventory_v2'
        AND EXISTS(SELECT 1 FROM profiled_inventory_semantic_heads h WHERE h.node_id=r.node_id AND h.boot_id=r.boot_id)
        AND EXISTS(SELECT 1 FROM execution_attempts a LEFT JOIN profiled_authority_hot p USING(attempt_id)
          WHERE a.node_id=r.node_id AND (a.holds_task OR COALESCE(p.state->>'status',a.state->>'status','unknown') NOT IN ('finished','declined','never_granted'))))
      ORDER BY r.newest DESC LIMIT $3)"#;
    Sweep { pool, now, batch }.statement(query, keep).await
}

/// One bounded pass. Inject `now` and `tasks` for deterministic database tests.
/// The batch argument may lower the production limit, never raise it.
pub async fn collect(
    pool: &PgPool,
    tasks: &dyn TaskState,
    now: i64,
    batch: i64,
) -> anyhow::Result<Report> {
    anyhow::ensure!(
        now > 0 && (1..=BATCH).contains(&batch),
        "invalid retention bounds"
    );
    refresh(pool, tasks, now, batch).await?;
    let mut report = Report::new();
    let sweep = Sweep { pool, now, batch };
    sweep.fence_closed_attempts().await?;
    sweep.observation_events(&mut report).await?;
    sweep.observation_projections(&mut report).await?;
    sweep.packets(&mut report).await?;
    sweep.outboxes(&mut report).await?;
    sweep.terminals(&mut report).await?;
    sweep.mail(&mut report).await?;
    sweep.attachments_and_snapshots(&mut report).await?;
    Ok(report)
}

impl Sweep<'_> {
    async fn fence_closed_attempts(self) -> anyhow::Result<()> {
        // A fence closes old observation ingest before history or canonical call
        // ownership disappears. Watermarks still reject replay of removed packets.
        self.statement(
            &format!(
                r#"INSERT INTO retention_closed_attempts(attempt_id,closed_at_ms)
      SELECT e.attempt_id,$1 FROM execution_attempts e WHERE {ELIGIBLE}
      AND NOT EXISTS(SELECT 1 FROM retention_closed_attempts c WHERE c.attempt_id=e.attempt_id)
      ORDER BY e.attempt_id LIMIT $3 ON CONFLICT DO NOTHING"#
            ),
            self.now - 14 * DAY,
        )
        .await?;
        Ok(())
    }

    async fn observation_events(self, report: &mut Report) -> anyhow::Result<()> {
        let Self { pool, now, batch } = self;
        // Node locks match ingestion's (`lock_observation_node`) and serialize counters and fences.
        let nodes: Vec<Uuid> = sqlx::query_scalar(&format!(
            r#"SELECT DISTINCT o.node_id FROM observation_events o
      JOIN execution_attempts e USING(attempt_id) JOIN retention_closed_attempts c USING(attempt_id)
      WHERE o.recorded_at_ms<$2 AND {ELIGIBLE} ORDER BY o.node_id LIMIT $3"#
        ))
        .bind(now)
        .bind(now - 14 * DAY)
        .bind(batch)
        .fetch_all(pool)
        .await?;
        // One node per run bounds the transaction and work even with many nodes.
        if let Some(node) = nodes.first() {
            let mut tx = pool.begin().await?;
            sqlx::query("SET LOCAL statement_timeout='10s'")
                .execute(&mut *tx)
                .await?;
            sqlx::query("SET LOCAL aq.row_retention='on'")
                .execute(&mut *tx)
                .await?;
            lock_observation_node(&mut tx, *node).await?;
            let ids: Vec<Uuid> = sqlx::query_scalar(&format!(r#"SELECT o.event_id FROM observation_events o
          JOIN execution_attempts e USING(attempt_id) JOIN retention_closed_attempts c USING(attempt_id)
          WHERE o.node_id=$4 AND o.recorded_at_ms<$2 AND {ELIGIBLE} ORDER BY o.sequence LIMIT $3"#))
            .bind(now).bind(now-14*DAY).bind(batch).bind(node).fetch_all(&mut *tx).await?;
            let n = sqlx::query("DELETE FROM observation_facts WHERE event_id=ANY($1)")
                .bind(&ids)
                .execute(&mut *tx)
                .await?
                .rows_affected();
            report.insert("observation_facts", n);
            // Each deleted event leaves its attempt's quota share too.
            let gone: Vec<(Uuid, i64)> = sqlx::query_as(
                "WITH gone AS (DELETE FROM observation_events WHERE event_id=ANY($1) RETURNING attempt_id) \
                 SELECT attempt_id,count(*) FROM gone GROUP BY attempt_id ORDER BY attempt_id",
            )
            .bind(&ids)
            .fetch_all(&mut *tx)
            .await?;
            let mut n = 0;
            for (attempt, events) in gone {
                let held = observation_quota::Held { events, bytes: 0 };
                observation_quota::uncharge(&mut tx, *node, attempt, held).await?;
                n += events as u64;
            }
            report.insert("observation_events", n);
            sqlx::query("UPDATE observation_nodes SET event_count=event_count-$2 WHERE node_id=$1")
                .bind(node)
                .bind(n as i64)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
        }
        report.entry("observation_events").or_default();
        report.entry("observation_facts").or_default();
        Ok(())
    }

    async fn observation_projections(self, report: &mut Report) -> anyhow::Result<()> {
        // Canonical heads outlive facts until their original attempt is fenced and
        // every event/fact is gone. Their projections go last.
        for (table, query) in [
            (
                "observation_call_heads",
                format!(
                    r#"DELETE FROM observation_call_heads WHERE call_key IN (
          SELECT o.call_key FROM observation_call_heads o JOIN execution_attempts e ON e.attempt_id=o.owner_attempt_id
          JOIN retention_closed_attempts c USING(attempt_id) WHERE {ELIGIBLE}
          AND NOT EXISTS(SELECT 1 FROM observation_facts f WHERE f.call_key=o.call_key)
          AND NOT EXISTS(SELECT 1 FROM observation_events v WHERE v.attempt_id=e.attempt_id)
          ORDER BY o.call_key LIMIT $3)"#
                ),
            ),
            (
                "observation_attempt_projections",
                format!(
                    r#"DELETE FROM observation_attempt_projections WHERE attempt_id IN (
          SELECT o.attempt_id FROM observation_attempt_projections o JOIN execution_attempts e USING(attempt_id)
          JOIN retention_closed_attempts c USING(attempt_id) WHERE {ELIGIBLE} AND o.last_recorded_at_ms<$2
          AND NOT EXISTS(SELECT 1 FROM observation_events v WHERE v.attempt_id=e.attempt_id)
          AND NOT EXISTS(SELECT 1 FROM observation_call_heads h WHERE h.owner_attempt_id=e.attempt_id)
          ORDER BY o.attempt_id LIMIT $3)"#
                ),
            ),
            (
                "observation_projections",
                format!(
                    r#"DELETE FROM observation_projections WHERE lineage_id IN (
          SELECT o.lineage_id FROM observation_projections o WHERE o.last_recorded_at_ms<$2
          AND EXISTS(SELECT 1 FROM observation_sources s JOIN execution_attempts e USING(attempt_id)
            JOIN retention_closed_attempts c USING(attempt_id) WHERE s.authority#>>'{{binding,lineage_id}}'=o.lineage_id::text AND {ELIGIBLE})
          AND NOT EXISTS(SELECT 1 FROM observation_events v WHERE v.lineage_id=o.lineage_id)
          AND NOT EXISTS(SELECT 1 FROM observation_call_heads h WHERE h.lineage_id=o.lineage_id)
          ORDER BY o.lineage_id LIMIT $3)"#
                ),
            ),
        ] {
            report.insert(table, self.statement(&query, self.now - 14 * DAY).await?);
        }
        Ok(())
    }

    async fn attachments_and_snapshots(self, report: &mut Report) -> anyhow::Result<()> {
        // Staged owner attachments never bound to a message expire after 24h.
        // Bound rows follow their append-only owner message (ON DELETE CASCADE).
        let query = "DELETE FROM global_supervisor_attachments WHERE attachment_id IN (SELECT attachment_id FROM global_supervisor_attachments WHERE message_id IS NULL AND created_at_ms<=$2 ORDER BY created_at_ms LIMIT $3)";
        report.insert(
            "global_supervisor_attachments",
            self.statement(query, self.now - DAY).await?,
        );
        // Observation rows are latest per scope/source, and expire in <=1 hour.
        // Keep worker evidence until its original task has settled for 30 days.
        let query = format!(
            r#"DELETE FROM intelligence_observations WHERE scope_source_digest IN (
      SELECT o.scope_source_digest FROM intelligence_observations o
      WHERE (o.observation->>'received_at_ms')::bigint<$2 AND (o.observation->>'expires_at_ms')::bigint<$1
      AND (o.observation#>>'{{source,kind}}'='operator' OR EXISTS(SELECT 1 FROM execution_attempts e
        WHERE e.attempt_id::text=o.observation#>>'{{source,attempt_id}}' AND {ELIGIBLE}))
      ORDER BY o.scope_source_digest LIMIT $3)"#
        );
        report.insert(
            "intelligence_observations",
            self.statement(&query, self.now - 30 * DAY).await?,
        );
        // node_id is the PK: every row is already the latest snapshot for that node.
        report.insert("intelligence_node_snapshots", 0);
        Ok(())
    }

    async fn packets(self, report: &mut Report) -> anyhow::Result<()> {
        let Self { pool, now, batch } = self;
        let mut tx = pool.begin().await?;
        sqlx::query("SET LOCAL statement_timeout='10s'")
            .execute(&mut *tx)
            .await?;
        sqlx::query("SET LOCAL aq.row_retention='on'")
            .execute(&mut *tx)
            .await?;
        // Lock nodes as ingestion does (`lock_observation_node`). Candidates
        // whose attempts are not all fenced/eligible or still have events stay put,
        // and so do those with a quarantined record not yet recovered.
        let query = format!(
            r#"SELECT p.node_id,p.message_id,p.charged_bytes,p.attempt_ids FROM observation_packet_retention p
      WHERE p.recorded_at_ms<$2 AND cardinality(p.attempt_ids)>0
      AND NOT EXISTS(SELECT 1 FROM unnest(p.attempt_ids) a(id) WHERE NOT EXISTS(
        SELECT 1 FROM execution_attempts e JOIN retention_closed_attempts c USING(attempt_id) WHERE e.attempt_id=a.id AND {ELIGIBLE}))
      AND NOT EXISTS(SELECT 1 FROM observation_events o WHERE o.node_id=p.node_id AND o.sequence BETWEEN p.first_sequence AND p.last_sequence)
      AND NOT EXISTS(SELECT 1 FROM observation_quarantine q WHERE q.node_id=p.node_id AND q.sequence BETWEEN p.first_sequence AND p.last_sequence
        AND NOT EXISTS(SELECT 1 FROM observation_quarantine_recoveries v WHERE v.node_id=q.node_id AND v.sequence=q.sequence))
      ORDER BY p.node_id,p.message_id LIMIT $3"#
        );
        let rows = sqlx::query(&query)
            .bind(now)
            .bind(now - 14 * DAY)
            .bind(batch)
            .fetch_all(&mut *tx)
            .await?;
        let mut deleted = 0;
        for row in &rows {
            let node: Uuid = row.get("node_id");
            let message: Uuid = row.get("message_id");
            lock_observation_node(&mut tx, node).await?;
            let charge: Option<i64> = sqlx::query_scalar("DELETE FROM observation_packet_retention WHERE node_id=$1 AND message_id=$2 RETURNING charged_bytes")
            .bind(node)
            .bind(message)
            .fetch_optional(&mut *tx)
            .await?;
            // Another collector may have removed a candidate while this transaction
            // waited for the node lock. Return its quota charge only once.
            let Some(charge) = charge else { continue };
            sqlx::query("DELETE FROM observation_packets WHERE node_id=$1 AND message_id=$2")
                .bind(node)
                .bind(message)
                .execute(&mut *tx)
                .await?;
            sqlx::query(
                "UPDATE observation_nodes SET retained_bytes=retained_bytes-$2 WHERE node_id=$1",
            )
            .bind(node)
            .bind(charge)
            .execute(&mut *tx)
            .await?;
            // Ingest charged a one-attempt packet to its attempt's share.
            if let [attempt] = row.get::<Vec<Uuid>, _>("attempt_ids")[..] {
                let held = observation_quota::Held {
                    events: 0,
                    bytes: charge,
                };
                observation_quota::uncharge(&mut tx, node, attempt, held).await?;
            }
            deleted += 1;
        }
        tx.commit().await?;
        report.insert("observation_packets", deleted);
        report.insert("observation_packet_retention", deleted);
        Ok(())
    }

    async fn outboxes(self, report: &mut Report) -> anyhow::Result<()> {
        for (table, done) in [
            ("agent_graph_outbox", "delivered AND notification_observed"),
            (
                "playbook_outbox",
                "status='engine_accepted' AND fanout_complete",
            ),
            ("review_owner_outbox", "acknowledged"),
            ("terminal_outbox", "acknowledged"),
        ] {
            // Age begins when ALL consumers have completed, never at enqueue time.
            self.statement(&format!("UPDATE {table} SET retention_completed_at_ms=$1 WHERE ctid IN (SELECT ctid FROM {table} WHERE ({done}) AND retention_completed_at_ms IS NULL AND $2<$1 LIMIT $3)"), self.now - 7 * DAY).await?;
            let authority=match table {
            "agent_graph_outbox"=>format!("EXISTS(SELECT 1 FROM agent_graph_operations o JOIN execution_attempts e USING(attempt_id) WHERE o.operation_id=b.operation_id AND {ELIGIBLE})"),
            "review_owner_outbox"=>"EXISTS(SELECT 1 FROM human_decision_requests d JOIN review_subjects s USING(subject_digest) JOIN retention_tasks t ON t.task_id=s.task_id AND t.workspace_id=s.workspace_id WHERE d.decision_id=b.decision_id AND d.state<>'pending' AND t.checked_at_ms=$1 AND t.settled_since_ms<$2 AND NOT EXISTS(SELECT 1 FROM execution_attempts e WHERE e.task_id=t.task_id AND (e.holds_task OR COALESCE((SELECT h.state->>'status' FROM profiled_authority_hot h WHERE h.attempt_id=e.attempt_id),e.state->>'status','unknown') NOT IN ('finished','declined','never_granted'))))".to_owned(),
            "terminal_outbox"=>format!("EXISTS(SELECT 1 FROM terminal_sessions s JOIN execution_attempts e USING(attempt_id) WHERE s.terminal_id=b.terminal_id AND {ELIGIBLE})"),
            // All fanout is complete, and each producer dedupes on its own
            // source row. The drive also deletes these on a rolling basis
            // (aq_playbook_host::retention).
            _=>"TRUE".into(),
        };
            let query = format!(
                "DELETE FROM {table} WHERE ctid IN (SELECT b.ctid FROM {table} b WHERE ({done}) AND retention_completed_at_ms<$2 AND {authority} ORDER BY retention_completed_at_ms LIMIT $3)"
            );
            report.insert(table, self.statement(&query, self.now - 7 * DAY).await?);
        }
        Ok(())
    }

    async fn terminals(self, report: &mut Report) -> anyhow::Result<()> {
        // Session end is conservatively the observation of all task attempts being
        // released. Do not destroy pending input, active subscriptions or receipts
        // while their explicit deadline/idempotency period remains open.
        for (table, extra) in [
            ("terminal_subscriptions", "b.expires_at_ms<$2"),
            ("terminal_control_acl", "b.expires_at_ms<$2"),
            (
                "terminal_input_receipts",
                "b.deadline_ms<$2 AND b.updated_at_ms<$2 AND b.disposition IN ('applied','delivery_unknown','expired','rejected')",
            ),
            ("terminal_operations", "b.created_at_ms<$2"),
        ] {
            let query = format!(
                r#"DELETE FROM {table} WHERE ctid IN (SELECT b.ctid FROM {table} b
          JOIN terminal_sessions s USING(terminal_id) JOIN execution_attempts e USING(attempt_id)
          WHERE {ELIGIBLE} AND {extra} ORDER BY b.terminal_id LIMIT $3)"#
            );
            report.insert(table, self.statement(&query, self.now - 7 * DAY).await?);
        }
        let query = format!(
            r#"DELETE FROM terminal_sessions WHERE terminal_id IN (SELECT s.terminal_id FROM terminal_sessions s
      JOIN execution_attempts e USING(attempt_id) WHERE {ELIGIBLE} AND s.observed_at_ms<$2
      AND NOT EXISTS(SELECT 1 FROM terminal_operations x WHERE x.terminal_id=s.terminal_id)
      AND NOT EXISTS(SELECT 1 FROM terminal_input_receipts x WHERE x.terminal_id=s.terminal_id)
      AND NOT EXISTS(SELECT 1 FROM terminal_subscriptions x WHERE x.terminal_id=s.terminal_id)
      AND NOT EXISTS(SELECT 1 FROM terminal_control_acl x WHERE x.terminal_id=s.terminal_id)
      AND NOT EXISTS(SELECT 1 FROM terminal_outbox x WHERE x.terminal_id=s.terminal_id)
      ORDER BY s.terminal_id LIMIT $3)"#
        );
        report.insert(
            "terminal_sessions",
            self.statement(&query, self.now - 7 * DAY).await?,
        );
        // Inspection ACL can be shared: remove only when no terminal still uses it.
        let query = r#"DELETE FROM session_inspection_acl WHERE ctid IN(SELECT b.ctid FROM session_inspection_acl b
      WHERE expires_at_ms<$2 AND $2<$1 AND NOT EXISTS(SELECT 1 FROM terminal_sessions s WHERE s.identity->'session'=b.session_identity)
      ORDER BY expires_at_ms LIMIT $3)"#;
        report.insert(
            "session_inspection_acl",
            self.statement(query, self.now - 7 * DAY).await?,
        );
        Ok(())
    }

    async fn mail(self, report: &mut Report) -> anyhow::Result<()> {
        let Self { pool, now, batch } = self;
        // There is no message TTL in the current schema. Session mail expires only
        // after its exact attempt has released; task mail needs a read receipt.
        // Global supervisor originals are authoritative append-only sources and
        // are deliberately excluded (their source guard also rejects deletion).
        let query = r#"SELECT m.message_id FROM mailbox_messages m JOIN retention_tasks t
      ON t.task_id::text=m.recipient->>'task_id' AND t.workspace_id::text=m.recipient->>'workspace_id'
      WHERE m.recipient->>'kind' IN ('task','session') AND m.created_at_ms<$2
      AND t.checked_at_ms=$1 AND t.settled_since_ms<$2
      AND NOT EXISTS(SELECT 1 FROM execution_attempts e LEFT JOIN profiled_authority_hot h USING(attempt_id)
        WHERE e.task_id=t.task_id AND (e.holds_task OR COALESCE(h.state->>'status',e.state->>'status','unknown') NOT IN ('finished','declined','never_granted')))
      AND (m.retention_ready_at_ms IS NOT NULL OR EXISTS(SELECT 1 FROM mailbox_receipts r WHERE r.message_id=m.message_id AND r.disposition='read' AND r.acknowledged_at_ms<$2)
        OR (m.recipient->>'kind'='session' AND EXISTS(SELECT 1 FROM execution_attempts e WHERE e.attempt_id::text=m.recipient->>'attempt_id' AND NOT e.holds_task)))
      ORDER BY m.created_at_ms,m.message_id LIMIT $3"#;
        let mut tx = pool.begin().await?;
        sqlx::query("SET LOCAL statement_timeout='10s'")
            .execute(&mut *tx)
            .await?;
        let ids: Vec<Uuid> = sqlx::query_scalar(query)
            .bind(now)
            .bind(now - 30 * DAY)
            .bind(batch)
            .fetch_all(&mut *tx)
            .await?;
        // Retain eligibility after the read receipt is removed in an earlier batch.
        sqlx::query("UPDATE mailbox_messages SET retention_ready_at_ms=COALESCE(retention_ready_at_ms,$2) WHERE message_id=ANY($1)")
        .bind(&ids).bind(now).execute(&mut *tx).await?;
        // Each child also has its own batch cap. A parent waits for another tick
        // when it has more than one batch of historical attempts/deliveries.
        for table in ["mailbox_receipts", "mailbox_deliveries"] {
            let n=sqlx::query(&format!("DELETE FROM {table} WHERE ctid IN (SELECT ctid FROM {table} WHERE message_id=ANY($1) LIMIT $2)"))
            .bind(&ids).bind(batch).execute(&mut *tx).await?.rows_affected();
            report.insert(table, n);
        }
        let n=sqlx::query("DELETE FROM mailbox_messages m WHERE message_id=ANY($1) AND NOT EXISTS(SELECT 1 FROM mailbox_receipts r WHERE r.message_id=m.message_id) AND NOT EXISTS(SELECT 1 FROM mailbox_deliveries d WHERE d.message_id=m.message_id)")
        .bind(&ids).execute(&mut *tx).await?.rows_affected();
        tx.commit().await?;
        report.insert("mailbox_messages", n);
        Ok(())
    }
}

#[async_trait::async_trait]
impl<T: TaskState + ?Sized> TaskState for Option<std::sync::Arc<T>> {
    async fn node(&self, workspace: Uuid, task: Uuid) -> anyhow::Result<serde_json::Value> {
        match self {
            Some(rt) => rt.node(workspace, task).await,
            None => anyhow::bail!("no Graph runtime"),
        }
    }
    async fn completed(&self, workspace: Uuid, task: Uuid) -> anyhow::Result<bool> {
        match self {
            Some(rt) => rt.completed(workspace, task).await,
            None => Ok(false),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    struct Always(bool);
    #[async_trait::async_trait]
    impl TaskState for Always {
        async fn node(&self, _: Uuid, _: Uuid) -> anyhow::Result<serde_json::Value> {
            let state = if self.0 { "completed" } else { "active" };
            Ok(serde_json::json!({"task_state":state,"deleted":false,"retired":false}))
        }
    }

    #[tokio::test]
    async fn option_arc_of_task_state_delegates_and_none_is_incomplete() {
        let (w, t) = (Uuid::nil(), Uuid::nil());
        assert!(Some(Arc::new(Always(true))).completed(w, t).await.unwrap());
        assert!(!None::<Arc<Always>>.completed(w, t).await.unwrap());
        assert!(Some(Arc::new(Always(true))).closed(w, t).await.unwrap());
        assert!(!Some(Arc::new(Always(false))).closed(w, t).await.unwrap());
        assert!(
            None::<Arc<Always>>.closed(w, t).await.is_err(),
            "no observation"
        );
    }
}

/// The native registration history, `profiled_native_registration_history`
/// (architecture 0006; one row per node boot): keeps each node's newest `keep`
/// rows and deletes at most `delete_batch` older ones. Never deleted: a row a
/// launch registration, a launch closure or a phase execution grant names. A
/// registration whose row was deleted is recorded again when the node repeats it.
pub async fn registration_history(
    pool: &PgPool,
    now: i64,
    log: &HeartbeatLog,
) -> anyhow::Result<u64> {
    let (keep, batch) = log
        .bounds()
        .filter(|_| now > 0)
        .ok_or_else(|| anyhow::anyhow!("invalid registration history bounds"))?;
    // $2 = keep per node, $3 = batch size.
    let query = r#"DELETE FROM profiled_native_registration_history WHERE registration_id IN (
      SELECT r.registration_id FROM (
        SELECT h.registration_id,row_number() OVER (PARTITION BY h.node_id
          ORDER BY h.recorded_at_ms DESC,h.registration_id DESC) AS newest
        FROM profiled_native_registration_history h) r
      WHERE r.newest>$2
      AND NOT EXISTS(SELECT 1 FROM profiled_launch_registrations x WHERE x.registration_id=r.registration_id)
      AND NOT EXISTS(SELECT 1 FROM profiled_launch_closures x WHERE x.registration_id=r.registration_id)
      AND NOT EXISTS(SELECT 1 FROM profiled_phase_execution_grants x WHERE x.registration_id=r.registration_id)
      ORDER BY r.newest DESC LIMIT $3)"#;
    Sweep { pool, now, batch }.statement(query, keep).await
}
