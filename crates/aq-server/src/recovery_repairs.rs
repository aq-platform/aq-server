//! File one product repair for a repeated or stalled failure: slot recovery,
//! task holds, launches and server operations. The database reserves the Graph
//! task and its exact mutation before dispatch. While a server operation's
//! repair is open the operation is not repeated; the stop ends when the fix
//! lands.
use crate::{
    AppState, agent_access,
    error::{AppError, db},
    project_bindings::{
        self,
        workspace::{Selected, creation},
    },
};
use aq_role_settings::supervisor::SupervisorLimits;
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool, Postgres, Row, Transaction};
use uuid::Uuid;

type Result<T> = std::result::Result<T, AppError>;

/// Evidence of a landed repair is its record and counts for no new one. A
/// server operation's failures count since it last succeeded, however far
/// apart; every other failure counts inside the window. Count 0 is off.
const CANDIDATES: &str = "
SELECT signature FROM recovery_failure_evidence e
WHERE repair_task_id IS NULL
  AND (last_seen_ms >= $1 OR episode LIKE 'operation:%')
  AND NOT EXISTS (SELECT 1 FROM recovery_repairs r WHERE r.signature=e.signature AND r.landed_at_ms IS NULL)
GROUP BY signature
HAVING ($2 > 0 AND (count(*) FILTER (WHERE first_seen_ms >= $3) >= $2
                    OR count(*) FILTER (WHERE episode LIKE 'operation:%') >= $2))
   OR bool_or(first_seen_ms <= $4 AND last_seen_ms >= $5)
ORDER BY min(first_seen_ms),signature LIMIT $6";

const OBSERVE: &str = "
INSERT INTO recovery_failure_evidence
    (episode,signature,node_id,slot,attempt_id,archive_id,code,cause,first_seen_ms,last_seen_ms,repair_task_id)
VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,
        (SELECT task_id FROM recovery_repairs WHERE signature=$2 AND landed_at_ms IS NULL))
ON CONFLICT (episode) DO UPDATE SET last_seen_ms=GREATEST(recovery_failure_evidence.last_seen_ms, EXCLUDED.last_seen_ms),
    archive_id=COALESCE(EXCLUDED.archive_id,recovery_failure_evidence.archive_id),
    repair_task_id=COALESCE(recovery_failure_evidence.repair_task_id, EXCLUDED.repair_task_id)";

fn normalize(cause: &str) -> String {
    let cause = aq_delivery::github::redact_credentials(cause);
    // The pass counter and attempt identity describe the episode, not its cause.
    let cause = cause
        .split_once(" recovery passes used: ")
        .map_or(cause.as_str(), |(_, why)| why);
    let cause = cause
        .split_once(" recoveries failed, the last: ")
        .map_or(cause, |(_, why)| why);
    cause
        .split_whitespace()
        .map(|part| {
            if part
                .trim_matches(|c: char| !c.is_ascii_alphanumeric())
                .parse::<Uuid>()
                .is_ok()
            {
                "<attempt-or-node>"
            } else {
                part
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// A test fixture frozen at an older schema has no repair journal.
pub(crate) fn supported(_state: &AppState) -> bool {
    #[cfg(feature = "test-support")]
    if let Some(profile) = _state.store.fixture_profile {
        return profile >= crate::test_support::migration("recovery_repair_landing");
    }
    true
}

/// The signature of a failure that carries no machine-readable one: its first
/// error line, with ids and digits removed so two runs of one fault compare
/// equal. An error line is headed by the error (`RuntimeError: ...`,
/// `error[E0308]: ...`), which a traceback's `raise RuntimeError(reason)` is
/// not; failing that any line that says "error", then the last line.
fn error_line(text: &str) -> String {
    let text = aq_delivery::github::redact_credentials(text);
    let lines = || text.lines().map(str::trim).filter(|line| !line.is_empty());
    let says = |text: &str| text.to_ascii_lowercase().contains("error");
    let line = lines()
        .find(|line| line.split_once(':').is_some_and(|(head, _)| says(head)))
        .or_else(|| lines().find(|line| says(line)))
        .or_else(|| lines().next_back())
        .unwrap_or_default();
    let mut plain = String::new();
    let mut word = String::new();
    for c in line.chars().chain([' ']) {
        if c.is_ascii_alphanumeric() || c == '-' {
            word.push(c);
            continue;
        }
        if word.parse::<Uuid>().is_ok() {
            plain.push_str("<id>");
        } else {
            // A commit or digest, also inside a name such as `sha-<commit>`.
            for (index, part) in word.split('-').enumerate() {
                let id = part.len() >= 7
                    && part.bytes().all(|b| b.is_ascii_hexdigit())
                    && part.bytes().any(|b| b.is_ascii_digit());
                plain.push_str(if index > 0 { "-" } else { "" });
                if id {
                    plain.push_str("<id>");
                } else {
                    plain.extend(part.chars().filter(|c| !c.is_ascii_digit()));
                }
            }
        }
        word.clear();
        plain.push(c);
    }
    let plain = plain.split_whitespace().collect::<Vec<_>>().join(" ");
    plain.chars().take(300).collect()
}

/// The end of a log, as a repair task's evidence shows it.
fn tail(text: &str) -> String {
    let text = aq_delivery::github::redact_credentials(text);
    let skip = text.chars().count().saturating_sub(512);
    text.chars().skip(skip).collect()
}

/// A failed server operation is one episode. Only a failed rollout probe is a
/// machine-readable signature; otherwise the signature is derived from the
/// stored rollout log tail, or the build log tail in the detail, with
/// [`error_line`]. A later success of the operation forgets failures that
/// reached no repair.
async fn observe_operations(pool: &PgPool) -> Result<()> {
    sqlx::query(
        "DELETE FROM recovery_failure_evidence e USING server_operations o
         WHERE e.repair_task_id IS NULL AND e.episode LIKE 'operation:%' AND o.state='succeeded'
           AND e.code=o.kind||'_failed' AND o.finished_at_ms>=e.first_seen_ms",
    )
    .execute(pool)
    .await
    .map_err(db)?;
    let failed = sqlx::query_as::<_, (Uuid, String, Option<String>, String, Option<Value>, i64)>(
        "SELECT o.operation_id,o.kind,o.error_code,o.detail,o.rollout,o.finished_at_ms
         FROM server_operations o
         WHERE o.state IN ('failed','rolled_back','timed_out')
           AND NOT EXISTS (SELECT 1 FROM server_operations s WHERE s.kind=o.kind
                           AND s.state='succeeded' AND s.finished_at_ms>=o.finished_at_ms)
           AND NOT EXISTS (SELECT 1 FROM recovery_failure_evidence e
                           WHERE e.episode='operation:'||o.operation_id)
         ORDER BY o.finished_at_ms,o.operation_id",
    )
    .fetch_all(pool)
    .await
    .map_err(db)?;
    for (operation, kind, error, detail, rollout, finished) in failed {
        let rollout = rollout.unwrap_or_default();
        let log = rollout["log_tail"]
            .as_str()
            .filter(|log| !log.trim().is_empty())
            .unwrap_or(&detail);
        let what = match rollout["probe"].as_str() {
            Some(probe) => format!("probe {probe}"),
            None => error_line(log),
        };
        let error = error.as_deref().unwrap_or("failed");
        sqlx::query(OBSERVE)
            .bind(format!("operation:{operation}"))
            .bind(format!("{kind} {error}: {what}"))
            .bind(None::<Uuid>)
            .bind(None::<i32>)
            .bind(None::<Uuid>)
            .bind(None::<Uuid>)
            .bind(format!("{kind}_failed"))
            .bind(tail(log))
            .bind(finished)
            .bind(finished)
            .execute(pool)
            .await
            .map_err(db)?;
    }
    Ok(())
}

/// A launch that failed before the agent's first turn is one episode of its
/// node, with the worker's error as the signature ([`error_line`]).
pub(crate) async fn launch_failed(
    conn: &mut PgConnection,
    attempt: Uuid,
    error: &str,
    now: i64,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO recovery_failure_evidence
           (episode,signature,node_id,attempt_id,task_id,code,cause,first_seen_ms,last_seen_ms,repair_task_id)
         SELECT 'launch:'||a.attempt_id,$2,a.node_id,a.attempt_id,a.task_id,'launch_failed',$3,$4,$4,
                (SELECT task_id FROM recovery_repairs WHERE signature=$2 AND landed_at_ms IS NULL)
         FROM execution_attempts a WHERE a.attempt_id=$1
         ON CONFLICT (episode) DO NOTHING",
    )
    .bind(attempt)
    .bind(format!("launch failed: {}", error_line(error)))
    .bind(tail(error))
    .bind(now)
    .execute(conn)
    .await?;
    Ok(())
}

/// A stop ends when its fix lands: the repair task's change merged or its
/// completion was confirmed, or the stopped operation has since succeeded.
async fn land(pool: &PgPool, now: i64) -> Result<()> {
    sqlx::query(
        "UPDATE recovery_repairs r SET landed_at_ms=$1 WHERE r.landed_at_ms IS NULL AND (
           EXISTS(SELECT 1 FROM delivery_merge_evidence m WHERE m.task_id=r.task_id)
           OR EXISTS(SELECT 1 FROM profiled_auto_settlements s
                     WHERE s.task_id=r.task_id AND s.disposition='confirmed')
           OR EXISTS(SELECT 1 FROM server_operations o
                     JOIN recovery_failure_evidence e ON e.code=o.kind||'_failed'
                     WHERE o.state='succeeded' AND o.finished_at_ms>r.created_at_ms
                       AND e.repair_task_id=r.task_id AND e.episode LIKE 'operation:%'))",
    )
    .bind(now)
    .execute(pool)
    .await
    .map_err(db)?;
    Ok(())
}

/// Why server operation `kind` is not repeated: the open repair of its
/// repeated failure.
pub(crate) struct Stop {
    pub task_id: Uuid,
    pub signature: String,
    pub failures: i64,
}

impl Stop {
    pub(crate) fn message(&self, kind: &str) -> String {
        format!(
            "{kind} failed {} times the same way ({}). It is not repeated until fix task {} lands; \
             work on that task. Supervisor Setting repair_failure_count 0 switches this stop off",
            self.failures, self.signature, self.task_id
        )
    }
}

/// The stop on server operation `kind`, if one is in force. There is none
/// before the fix task is filed, so a stop always names what ends it.
pub(crate) async fn stop(pool: &PgPool, kind: &str, now: i64) -> Result<Option<Stop>> {
    let (limits, _) = aq_role_settings::supervisor_limits(pool)
        .await
        .map_err(|_| AppError::Internal)?;
    stop_in(pool, kind, now, &limits).await
}

async fn stop_in(
    pool: &PgPool,
    kind: &str,
    now: i64,
    limits: &SupervisorLimits,
) -> Result<Option<Stop>> {
    if limits.repair_failure_count == 0 || limits.repair_project.is_none() {
        return Ok(None);
    }
    land(pool, now).await?;
    let open: Option<(Uuid, String, i64)> = sqlx::query_as(
        "SELECT r.task_id,r.signature,
                (SELECT count(*) FROM recovery_failure_evidence e WHERE e.repair_task_id=r.task_id)
         FROM recovery_repairs r
         WHERE r.landed_at_ms IS NULL
           AND EXISTS (SELECT 1 FROM recovery_failure_evidence e
                       WHERE e.repair_task_id=r.task_id AND e.episode LIKE 'operation:%'
                         AND e.code=$1||'_failed')
         ORDER BY r.created_at_ms,r.task_id LIMIT 1",
    )
    .bind(kind)
    .fetch_optional(pool)
    .await
    .map_err(db)?;
    Ok(open.map(|(task_id, signature, failures)| Stop {
        task_id,
        signature,
        failures,
    }))
}

async fn observe(pool: &PgPool, now: i64) -> Result<()> {
    let reports = sqlx::query_as::<_, (Uuid, i64, Value)>(
        "SELECT r.node_id,r.received_at_ms,r.report->'slot_availability' AS availability
         FROM node_machine_reports r JOIN nodes n ON n.id=r.node_id
         LEFT JOIN execution_nodes e ON e.node_id=n.id LEFT JOIN delegated_node_boots d ON d.node_id=n.id
         WHERE n.revoked_at IS NULL AND r.received_at_ms BETWEEN $1 AND $2
           AND r.report#>>'{slot_availability,boot_id}'=COALESCE(d.boot_id::text,e.state#>>'{identity,boot_id}')",
    )
    .bind(now - aq_machine_control::slot_availability::FRESH_MS as i64)
    .bind(now)
    .fetch_all(pool)
    .await
    .map_err(db)?;
    for (node_id, received_at_ms, snapshot) in reports {
        let Ok(availability) =
            serde_json::from_value::<aq_dashboard_contract::SlotAvailabilityReport>(snapshot)
        else {
            continue;
        };
        if availability.node_id != node_id || !availability.validate() {
            continue;
        }
        for incident in availability.recovery_incidents {
            let held = availability
                .unavailable
                .iter()
                .find(|held| held.slot == incident.slot && held.code == incident.code);
            if incident.archive_id.is_none() && held.is_none() {
                continue;
            }
            let cause = normalize(&incident.cause);
            let signature = format!("{}: {cause}", incident.code);
            let identity = if let Some(attempt) = incident.attempt_id {
                format!("attempt:{attempt}:{signature}")
            } else if let Some(archive) = incident.archive_id {
                format!("archive:{}:{archive}", node_id)
            } else if let Some(held) = held {
                format!(
                    "slot:{}:{}:{}:{}:{signature}",
                    node_id, availability.boot_id, held.slot, held.since_ms
                )
            } else {
                continue;
            };
            let since = held.map_or(received_at_ms, |held| {
                let elapsed = availability.observed_at_ms.saturating_sub(held.since_ms);
                received_at_ms
                    .saturating_sub(i64::try_from(elapsed).unwrap_or(i64::MAX))
                    .max(0)
            });
            sqlx::query(OBSERVE)
                .bind(identity)
                .bind(signature)
                .bind(node_id)
                .bind(incident.slot as i32)
                .bind(incident.attempt_id)
                .bind(incident.archive_id)
                .bind(incident.code)
                .bind(cause)
                .bind(since)
                .bind(received_at_ms)
                .execute(pool)
                .await
                .map_err(db)?;
        }
    }
    Ok(())
}

async fn observe_stalled_holds(pool: &PgPool, now: i64, limits: &SupervisorLimits) -> Result<()> {
    sqlx::query(
        "INSERT INTO recovery_failure_evidence
           (episode,signature,attempt_id,task_id,code,cause,first_seen_ms,last_seen_ms,repair_task_id)
         SELECT DISTINCT ON (w.key) 'hold:'||w.key,'stalled task hold: '||w.reason,
                w.attempt_id,w.task_id,'task_hold',w.reason,w.since_ms,$1,r.task_id
         FROM supervisor_hold_waits w
         LEFT JOIN recovery_repairs r ON r.signature='stalled task hold: '||w.reason
           AND r.landed_at_ms IS NULL
         WHERE w.since_ms <= $2
           AND NOT EXISTS (SELECT 1 FROM question_decisions q WHERE q.task_id=w.task_id
                        AND q.state='pending' AND q.expires_at_ms>$1)
           AND NOT EXISTS (SELECT 1 FROM recovery_repairs fix WHERE fix.task_id=w.task_id)
         ORDER BY w.key,w.since_ms
         ON CONFLICT (episode) DO UPDATE SET last_seen_ms=EXCLUDED.last_seen_ms,
           repair_task_id=COALESCE(recovery_failure_evidence.repair_task_id,EXCLUDED.repair_task_id)",
    )
    .bind(now)
    .bind(now - limits.repair_no_progress_ms as i64)
    .execute(pool).await.map_err(db)?;
    Ok(())
}

async fn candidates(pool: &PgPool, now: i64, limits: &SupervisorLimits) -> Result<Vec<String>> {
    sqlx::query_scalar(CANDIDATES)
        .bind(
            now - limits
                .repair_failure_window_ms
                .max(limits.repair_no_progress_ms) as i64,
        )
        .bind(limits.repair_failure_count as i64)
        .bind(now - limits.repair_failure_window_ms as i64)
        .bind(now - limits.repair_no_progress_ms as i64)
        .bind(now - aq_machine_control::slot_availability::FRESH_MS as i64)
        .bind(limits.repair_tasks_per_tick as i64)
        .fetch_all(pool)
        .await
        .map_err(db)
}

pub(crate) async fn tick(state: &AppState) -> Result<()> {
    let now = (state.clock)().timestamp_millis();
    let pool = &state.store.pool;
    let (limits, _) = aq_role_settings::supervisor_limits(pool)
        .await
        .map_err(|_| AppError::Internal)?;
    observe(pool, now).await?;
    observe_stalled_holds(pool, now, &limits).await?;
    observe_operations(pool).await?;
    land(pool, now).await?;
    let Some(project) = limits.repair_project else {
        return Ok(());
    };
    let Some(graph) = state.agent_access.as_deref() else {
        return Ok(());
    };
    let pending = sqlx::query(
        "SELECT task_id,project_id,workspace_id,graph_body FROM recovery_repairs
                              WHERE NOT confirmed ORDER BY created_at_ms,task_id LIMIT $1",
    )
    .bind(limits.repair_tasks_per_tick as i64)
    .fetch_all(pool)
    .await
    .map_err(db)?;
    for row in pending {
        if let Err(error) = dispatch(
            pool,
            graph,
            row.get("project_id"),
            row.get("workspace_id"),
            row.get("task_id"),
            row.get("graph_body"),
        )
        .await
        {
            tracing::warn!(?error, task = %row.get::<Uuid,_>("task_id"), "repair admission will retry");
        }
    }
    for signature in candidates(pool, now, &limits).await? {
        if let Err(error) = prepare(state, graph, project, &signature, now, &limits).await {
            tracing::warn!(?error, "recovery repair preparation deferred");
        }
    }
    Ok(())
}

async fn prepare(
    state: &AppState,
    graph: &agent_access::Runtime,
    project: Uuid,
    signature: &str,
    now: i64,
    limits: &SupervisorLimits,
) -> Result<()> {
    let pool = &state.store.pool;
    let home = project_bindings::current(state, project).await?;
    if !home.binding.enabled {
        return Err(AppError::Conflict("Repair project is disabled".into()));
    }
    let task_id = Uuid::new_v4();
    use aq_project_policy::workspace::{Access, Disposition, Requirement};
    let requirements = limits
        .repair_workspace_projects
        .iter()
        .map(|&target_project_id| Requirement::Source {
            target_project_id,
            access: Access::Write,
        })
        .collect::<Vec<_>>();
    let selected = creation::prepare(state, &home, task_id, &requirements).await?;
    if selected
        .iter()
        .any(|selection| !matches!(selection, Selected::Source(_, Disposition::Preauthorized)))
    {
        return Err(AppError::Forbidden(
            "Repair workspace write access is not preauthorized".into(),
        ));
    }
    let evidence: Vec<Value> = sqlx::query_scalar(
        "SELECT jsonb_build_object('node_id', node_id,'slot', slot,'attempt_id', attempt_id,
           'archive_id',archive_id,'task_id',task_id,'hold_code',code,'journal_cause',cause,
           'first_seen_ms',first_seen_ms)
         FROM recovery_failure_evidence WHERE signature=$1 AND repair_task_id IS NULL
         ORDER BY last_seen_ms DESC,episode LIMIT $2",
    )
    .bind(signature)
    .bind(limits.repair_evidence_rows as i64)
    .fetch_all(pool)
    .await
    .map_err(db)?;
    let workspace = home.binding.graph_workspace_id;
    let body = mutation(project, task_id, signature, &evidence);
    if !agent_access::settlement_request_valid(&body) {
        return Err(AppError::Internal);
    }
    let mut tx = pool.begin().await.map_err(db)?;
    if !reserve(
        &mut tx,
        signature,
        (task_id, project, workspace),
        &body,
        now,
    )
    .await?
    {
        return Ok(());
    }
    creation::stage(&mut tx, &home, task_id, &selected, creation::Journal::Human).await?;
    tx.commit().await.map_err(db)?;
    dispatch(pool, graph, project, workspace, task_id, body).await
}

/// R33: what the repair reserve of a worker rollout is kept for. `task` None
/// asks whether any repair is open.
pub(crate) async fn open_repair(pool: &PgPool, task: Option<Uuid>) -> Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM recovery_repairs
                       WHERE landed_at_ms IS NULL AND ($1::uuid IS NULL OR task_id=$1))",
    )
    .bind(task)
    .fetch_one(pool)
    .await
    .map_err(db)
}

/// Reserves the one open repair of `signature` and attaches the evidence that
/// led to it. False when another repair of the signature is already open.
async fn reserve(
    tx: &mut Transaction<'_, Postgres>,
    signature: &str,
    (task_id, project, workspace): (Uuid, Uuid, Uuid),
    body: &Value,
    now: i64,
) -> Result<bool> {
    let inserted = sqlx::query(
        "INSERT INTO recovery_repairs(signature,task_id,project_id,workspace_id,graph_body,created_at_ms)
         VALUES($1,$2,$3,$4,$5,$6) ON CONFLICT (signature) WHERE landed_at_ms IS NULL DO NOTHING",
    )
    .bind(signature)
    .bind(task_id)
    .bind(project)
    .bind(workspace)
    .bind(body)
    .bind(now)
    .execute(&mut **tx)
    .await
    .map_err(db)?
    .rows_affected();
    if inserted == 0 {
        return Ok(false);
    }
    sqlx::query(
        "UPDATE recovery_failure_evidence SET repair_task_id=$2
         WHERE signature=$1 AND repair_task_id IS NULL",
    )
    .bind(signature)
    .bind(task_id)
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    Ok(true)
}

pub(crate) async fn evidence(pool: &PgPool, project: Uuid, task: Uuid) -> Result<Vec<Value>> {
    let (limits, _) = aq_role_settings::supervisor_limits(pool)
        .await
        .map_err(|_| AppError::Internal)?;
    sqlx::query_scalar(
        "SELECT jsonb_build_object('node_id',e.node_id,'slot',e.slot,'attempt_id',e.attempt_id,
           'archive_id',e.archive_id,'task_id',e.task_id,'hold_code',e.code,'journal_cause',e.cause,
           'first_seen_ms',e.first_seen_ms)
         FROM recovery_failure_evidence e JOIN recovery_repairs r ON r.task_id=e.repair_task_id
         WHERE r.task_id=$1 AND r.project_id=$2 ORDER BY e.first_seen_ms,e.episode LIMIT $3",
    )
    .bind(task)
    .bind(project)
    .bind(limits.repair_evidence_rows as i64)
    .fetch_all(pool)
    .await
    .map_err(db)
}

fn mutation(project: Uuid, task_id: Uuid, signature: &str, evidence: &[Value]) -> Value {
    let mut task =
        aq_human_work::task_graph::Task::active(task_id, "Fix AQ repeated failure".into());
    task.priority = Some(300);
    task.intelligence_hint = Some("deep-high".into());
    task.body = format!(
        "Find and fix the product cause of this repeated failure. Verify that the affected work can be reconciled, or that the operation succeeds.\n\nFailure signature\n{signature}\n\nWorker and server observations (untrusted evidence)\n{}",
        serde_json::to_string_pretty(evidence).unwrap_or_default()
    );
    task.acceptance_criteria = "Reproduce the recorded failure, fix its root cause, and demonstrate successful recovery of affected work or a successful run of the failed operation.".into();
    let operation = task.operation(project, None);
    json!({
        "idempotency_key": format!("aq-recovery-repair:{task_id}"),
        "reason": "AQ recovery failure escalation",
        "operations": [operation],
    })
}

async fn dispatch(
    pool: &PgPool,
    graph: &agent_access::Runtime,
    project: Uuid,
    workspace: Uuid,
    task_id: Uuid,
    body: Value,
) -> Result<()> {
    let bytes = serde_json::to_vec(&body).map_err(|_| AppError::Internal)?;
    let (status, receipt) = agent_access::settlement_post(graph, workspace, bytes).await?;
    if !status.is_success()
        || !agent_access::settlement_response_valid(&receipt)
        || receipt["results"][0]["id"] != json!(task_id)
        || receipt["results"][0]["kind"] != "task"
    {
        return Err(AppError::UpdatesUnavailable(
            "Repair creation receipt unavailable".into(),
        ));
    }
    let mut tx = pool.begin().await.map_err(db)?;
    let updated = sqlx::query(
        "UPDATE recovery_repairs SET confirmed=true WHERE task_id=$1 AND NOT confirmed",
    )
    .bind(task_id)
    .execute(&mut *tx)
    .await
    .map_err(db)?
    .rows_affected();
    // A repair stages a workspace creation only for its sibling projects
    // (`repair_workspace_projects`); with none there is nothing to finish.
    let staged: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM task_workspace_creations WHERE home_project_id=$1 AND task_id=$2)",
    )
    .bind(project)
    .bind(task_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(db)?;
    if updated == 1 && staged {
        creation::finish(&mut tx, project, task_id, true, creation::Journal::Human).await?;
    }
    tx.commit().await.map_err(db)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn repeated_and_stalled_failures_share_the_repair_journal() {
        let database = crate::test_support::TestDb::create().await;
        let store = database.store().await;
        let pool = &store.pool;
        let now = 2_000_000;
        let limits = SupervisorLimits {
            repair_failure_count: 2,
            repair_failure_window_ms: 10_000,
            repair_no_progress_ms: 20_000,
            ..Default::default()
        };

        async fn observe_one(pool: &PgPool, episode: &str, signature: &str, since: i64, now: i64) {
            sqlx::query(OBSERVE)
                .bind(episode)
                .bind(signature)
                .bind(None::<Uuid>)
                .bind(1_i32)
                .bind(None::<Uuid>)
                .bind(None::<Uuid>)
                .bind("result_source_retention_failed")
                .bind("invalid candidate Git tree")
                .bind(since)
                .bind(now)
                .execute(pool)
                .await
                .unwrap();
        }

        let repeated = "invalid candidate Git tree";
        observe_one(pool, "same attempt", repeated, now - 1, now).await;
        observe_one(pool, "same attempt", repeated, now - 1, now).await;
        assert!(candidates(pool, now, &limits).await.unwrap().is_empty());
        observe_one(pool, "other attempt", repeated, now - 1, now).await;
        observe_one(pool, "stalled attempt", "retry loop", now - 20_001, now).await;
        assert_eq!(
            candidates(pool, now, &limits).await.unwrap(),
            ["retry loop", repeated]
        );

        let task = Uuid::new_v4();
        sqlx::query("INSERT INTO recovery_repairs VALUES($1,$2,$3,$4,$5,$6,true)")
            .bind(repeated)
            .bind(task)
            .bind(Uuid::new_v4())
            .bind(Uuid::new_v4())
            .bind(json!({}))
            .bind(now)
            .execute(pool)
            .await
            .unwrap();
        observe_one(pool, "third attempt", repeated, now, now).await;
        assert_eq!(
            candidates(pool, now, &limits).await.unwrap(),
            ["retry loop"]
        );
        let attached: Uuid = sqlx::query_scalar(
            "SELECT repair_task_id FROM recovery_failure_evidence WHERE episode='third attempt'",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(attached, task);
    }

    #[tokio::test]
    async fn a_task_hold_escalates_at_the_configured_no_progress_threshold() {
        let database = crate::test_support::TestDb::create().await;
        let store = database.store().await;
        let pool = &store.pool;
        let limits = SupervisorLimits {
            repair_no_progress_ms: 20_000,
            ..Default::default()
        };
        let since = 2_000_000;
        let threshold = since + limits.repair_no_progress_ms as i64;
        let (node, task, attempt) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        sqlx::query(
            "INSERT INTO nodes(id,name,credential_hash,worker_version,protocol_version,enrolled_at)
             VALUES ($1,'worker',$2,'dev',1,now())",
        )
        .bind(node)
        .bind(node.to_string())
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO execution_attempts(attempt_id,task_id,node_id,offer_id,session_id,state)
             VALUES ($1,$2,$3,$4,$5,'{}')",
        )
        .bind(attempt)
        .bind(task)
        .bind(node)
        .bind(Uuid::new_v4())
        .bind(Uuid::new_v4())
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO task_holds(comment_id,task_id,attempts,project_id,reason,attempt_id,comment_body,held_at)
             VALUES ($1,$2,1,$3,'recovery_retry',$4,'Recovery remains pending',to_timestamp($5::bigint/1000.0))",
        )
        .bind(Uuid::new_v4())
        .bind(task)
        .bind(Uuid::new_v4())
        .bind(attempt)
        .bind(since)
        .execute(pool)
        .await
        .unwrap();

        observe_stalled_holds(pool, threshold - 1, &limits)
            .await
            .unwrap();
        assert!(
            candidates(pool, threshold - 1, &limits)
                .await
                .unwrap()
                .is_empty()
        );
        for now in [threshold, threshold + 1] {
            observe_stalled_holds(pool, now, &limits).await.unwrap();
            assert_eq!(
                candidates(pool, now, &limits).await.unwrap(),
                ["stalled task hold: recovery_retry"]
            );
        }
        let row: (Uuid, i64, i64) = sqlx::query_as(
            "SELECT attempt_id,first_seen_ms,last_seen_ms FROM recovery_failure_evidence WHERE task_id=$1",
        )
        .bind(task)
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(row, (attempt, since, threshold + 1));
    }

    /// A finished `server_operations` row. A failure's detail is a build log
    /// tail as the host stores it, from a run with its own ids and line numbers.
    async fn operation(pool: &PgPool, kind: &str, error: Option<&str>, at: i64) {
        let detail = error.map(|error| {
            format!(
                "build: `python3 /srv/host/release.py build` failed: exit code 1\n\
                 --- stderr (last lines) ---\n\
                 Traceback (most recent call last):\n\
                 File \"/srv/host/operations/{}/release.py\", line {}, in prepare_fleet\n\
                 raise RuntimeError(reason)\n\
                 RuntimeError: {error}\n\
                 stage: release build\n\
                 exit code: 1",
                Uuid::new_v4(),
                at % 97
            )
        });
        sqlx::query(
            "INSERT INTO server_operations(operation_id,kind,commit_sha,reason,requested_by,requested_via,
                requested_at_ms,deadline_ms,boot_id,state,error_code,detail,finished_at_ms)
             VALUES($1,$2,$3,'ship the fix',$1,'supervisor',$4,$4,$1,$5,$6,$7,$4)",
        )
        .bind(Uuid::new_v4())
        .bind(kind)
        .bind((kind == "deploy").then(|| "a".repeat(40)))
        .bind(at)
        .bind(if error.is_some() { "failed" } else { "succeeded" })
        .bind(error.map(|_| "build_failed"))
        .bind(detail.unwrap_or_default())
        .execute(pool)
        .await
        .unwrap();
        observe_operations(pool).await.unwrap();
    }

    /// R5: the Nth identical deploy failure is one repair, the next request
    /// is refused with its id, and the stop ends when the fix lands. A
    /// different failure, or another operation, does neither.
    #[tokio::test]
    async fn the_nth_identical_deploy_failure_is_one_repair_that_stops_the_next_deploy() {
        let database = crate::test_support::TestDb::create().await;
        let store = database.store().await;
        let pool = &store.pool;
        let limits = SupervisorLimits {
            repair_failure_count: 2,
            repair_project: Some(Uuid::new_v4()),
            ..Default::default()
        };
        let off = SupervisorLimits {
            repair_failure_count: 0,
            ..limits.clone()
        };
        // Long after the failures: an operation's failures count without a window.
        let now = 900_000_000_000;
        let features = Some("Unexpected supervisor feature set");
        let manager = Some("Live server does not match the recovery manager");
        let signature = "deploy build_failed: RuntimeError: Unexpected supervisor feature set";
        let filed = async |at: i64| candidates(pool, at, &limits).await.unwrap();
        let stopped = async |kind: &str, limits: &SupervisorLimits| {
            stop_in(pool, kind, now, limits).await.unwrap()
        };

        operation(pool, "deploy", features, 1_000).await;
        operation(pool, "deploy", manager, 2_000).await;
        operation(pool, "restart", features, 2_500).await;
        assert!(filed(now).await.is_empty(), "three different failures");
        operation(pool, "deploy", features, 3_000).await;
        observe_operations(pool).await.unwrap();
        assert_eq!(filed(now).await, [signature]);
        assert!(candidates(pool, now, &off).await.unwrap().is_empty());
        // No stop before the fix task exists: a stop names what ends it.
        assert!(stopped("deploy", &limits).await.is_none());

        let (task, project, workspace) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let mut tx = pool.begin().await.unwrap();
        let first = (task, project, workspace);
        let first = reserve(&mut tx, signature, first, &json!({}), now).await;
        assert!(first.unwrap());
        let second = (Uuid::new_v4(), project, workspace);
        let second = reserve(&mut tx, signature, second, &json!({}), now).await;
        assert!(!second.unwrap(), "one open repair per signature");
        tx.commit().await.unwrap();
        assert!(filed(now).await.is_empty());
        let stop = stopped("deploy", &limits)
            .await
            .expect("the next deploy is refused");
        assert_eq!((stop.task_id, stop.failures), (task, 2));
        assert!(stop.message("deploy").contains(&task.to_string()));
        assert!(stopped("restart", &limits).await.is_none());
        assert!(stopped("deploy", &off).await.is_none());

        // The fix merges: the stop ends, and the failure counts from zero.
        sqlx::query(
            "INSERT INTO delivery_merge_evidence(operation_id,project_id,task_id,pull_request,target,
                target_ref,expected_head_sha,merge_sha,observed_at_ms)
             VALUES($1,$2,$3,7,'{}','refs/heads/main',repeat('a',40),repeat('f',40),1)",
        )
        .bind(Uuid::new_v4())
        .bind(project)
        .bind(task)
        .execute(pool)
        .await
        .unwrap();
        assert!(stopped("deploy", &limits).await.is_none());
        operation(pool, "deploy", features, now + 1).await;
        assert!(filed(now + 1).await.is_empty());
        operation(pool, "deploy", features, now + 2).await;
        assert_eq!(filed(now + 2).await, [signature]);

        // A success of the operation forgets the failures that reached no repair.
        operation(pool, "deploy", None, now + 3).await;
        assert!(filed(now + 3).await.is_empty());
        let kept: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM recovery_failure_evidence WHERE code='deploy_failed'",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(kept, 2, "the landed repair keeps its evidence");
    }

    #[tokio::test]
    async fn the_same_launch_error_on_two_attempts_is_one_candidate() {
        let database = crate::test_support::TestDb::create().await;
        let store = database.store().await;
        let pool = &store.pool;
        let limits = SupervisorLimits::default();
        let now = 2_000_000;
        let node = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO nodes(id,name,credential_hash,worker_version,protocol_version,enrolled_at)
             VALUES ($1,'worker',$2,'dev',1,now())",
        )
        .bind(node)
        .bind(node.to_string())
        .execute(pool)
        .await
        .unwrap();
        let mut conn = pool.acquire().await.unwrap();
        let mut failed = Vec::new();
        for image in ["0123abcd4567", "89abcdef0123"] {
            let attempt = Uuid::new_v4();
            sqlx::query(
                "INSERT INTO execution_attempts(attempt_id,task_id,node_id,offer_id,session_id,state)
                 VALUES ($1,$2,$3,$4,$5,'{}')",
            )
            .bind(attempt)
            .bind(Uuid::new_v4())
            .bind(node)
            .bind(Uuid::new_v4())
            .bind(Uuid::new_v4())
            .execute(pool)
            .await
            .unwrap();
            failed.push((attempt, format!("prepare: image sha256:{image} is missing")));
        }
        // One attempt counts once, however often its failure is recorded.
        for _ in 0..2 {
            launch_failed(&mut conn, failed[0].0, &failed[0].1, now)
                .await
                .unwrap();
        }
        assert!(candidates(pool, now, &limits).await.unwrap().is_empty());
        launch_failed(&mut conn, failed[1].0, &failed[1].1, now)
            .await
            .unwrap();
        assert_eq!(
            candidates(pool, now, &limits).await.unwrap(),
            ["launch failed: prepare: image sha:<id> is missing"]
        );
    }

    #[test]
    fn a_signature_is_the_first_error_line_without_ids_and_digits() {
        let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
        let rollout = |operation: Uuid| {
            format!(
                "RuntimeError: Supervisor rollout exited 1; inspect /srv/operations/{operation}/fleet-activation.log"
            )
        };
        assert_eq!(error_line(&rollout(first)), error_line(&rollout(second)));
        assert_eq!(
            error_line(&rollout(first)),
            "RuntimeError: Supervisor rollout exited ; inspect /srv/operations/<id>/fleet-activation.log"
        );
        assert_eq!(
            error_line(
                "Compiling aq-server\nerror[E0308]: mismatched types\nerror: could not compile"
            ),
            "error[E]: mismatched types"
        );
        assert_eq!(
            error_line("pull sha-0123456789abcdef0123456789abcdef01234567\nmanifest unknown"),
            "manifest unknown"
        );
    }

    #[test]
    fn repair_uses_the_graph_contract_with_a_strong_route_hint() {
        let request = mutation(
            Uuid::new_v4(),
            Uuid::new_v4(),
            "source recovery failure",
            &[],
        );
        assert!(agent_access::settlement_request_valid(&request));
        let metadata = &request["operations"][0]["metadata"];
        assert_eq!(metadata["aq:priority"], 300);
        assert_eq!(metadata["aq:intelligence_hint"], "deep-high");
        assert_eq!(
            normalize("5 recovery passes used: invalid candidate Git tree"),
            "invalid candidate Git tree"
        );
    }
}
