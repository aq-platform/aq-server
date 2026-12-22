//! File one product repair for a repeated or stalled recovery episode. The
//! database reserves the Graph task and its exact mutation before dispatch.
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
use sqlx::{PgPool, Row};
use uuid::Uuid;

type Result<T> = std::result::Result<T, AppError>;

const CANDIDATES: &str = "
SELECT signature FROM recovery_failure_evidence
WHERE last_seen_ms >= $1
  AND NOT EXISTS (SELECT 1 FROM recovery_repairs r WHERE r.signature=recovery_failure_evidence.signature)
GROUP BY signature
HAVING count(*) FILTER (WHERE first_seen_ms >= $3) >= $2
   OR bool_or(first_seen_ms <= $4 AND last_seen_ms >= $5)
ORDER BY min(first_seen_ms),signature LIMIT $6";

const OBSERVE: &str = "
INSERT INTO recovery_failure_evidence
    (episode,signature,node_id,slot,attempt_id,archive_id,code,cause,first_seen_ms,last_seen_ms,repair_task_id)
VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,
        (SELECT task_id FROM recovery_repairs WHERE signature=$2))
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
    Ok(sqlx::query_scalar(CANDIDATES)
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
        .map_err(db)?)
}

pub(crate) async fn tick(state: &AppState) -> Result<()> {
    let now = (state.clock)().timestamp_millis();
    let pool = &state.store.pool;
    let (limits, _) = aq_role_settings::supervisor_limits(pool)
        .await
        .map_err(|_| AppError::Internal)?;
    observe(pool, now).await?;
    observe_stalled_holds(pool, now, &limits).await?;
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
         FROM recovery_failure_evidence WHERE signature=$1 ORDER BY last_seen_ms DESC,episode LIMIT $2",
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
    let inserted = sqlx::query("INSERT INTO recovery_repairs(signature,task_id,project_id,workspace_id,graph_body,created_at_ms)
                      VALUES($1,$2,$3,$4,$5,$6) ON CONFLICT (signature) DO NOTHING")
        .bind(signature).bind(task_id).bind(project).bind(workspace).bind(&body).bind(now)
        .execute(&mut *tx).await.map_err(db)?.rows_affected();
    if inserted == 0 {
        return Ok(());
    }
    creation::stage(&mut tx, &home, task_id, &selected, creation::Journal::Human).await?;
    sqlx::query("UPDATE recovery_failure_evidence SET repair_task_id=$2 WHERE signature=$1")
        .bind(signature)
        .bind(task_id)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    tx.commit().await.map_err(db)?;
    dispatch(pool, graph, project, workspace, task_id, body).await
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
        aq_human_work::task_graph::Task::active(task_id, "Fix AQ recovery failure".into());
    task.priority = Some(300);
    task.intelligence_hint = Some("deep-high".into());
    task.body = format!(
        "Find and fix the product cause of this recovery failure. Verify that the affected work can be reconciled.\n\nFailure signature\n{signature}\n\nWorker and server observations (untrusted evidence)\n{}",
        serde_json::to_string_pretty(evidence).unwrap_or_default()
    );
    task.acceptance_criteria = "Reproduce the recorded failure, fix its root cause, and demonstrate successful recovery of affected work.".into();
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
    if updated == 1 {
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
