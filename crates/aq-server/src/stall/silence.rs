//! Evidence for a silence stop. Only the attempt's output and events reset
//! the clock. The worker heartbeat establishes that its node still responds.
use super::{engine::Target, evidence::HARNESS_SILENCE, policy::ExecutionPolicy, ports};
use crate::{
    AppState,
    error::{AppError, db},
    observations::quota,
};
use serde::Serialize;
use serde_json::json;
use sqlx::{PgConnection, Row};
use uuid::Uuid;

#[derive(Serialize)]
pub(crate) struct Sample {
    source: &'static str,
    node_id: Uuid,
    started_at_ms: u64,
    heartbeat_at_ms: u64,
    last_output_at_ms: Option<u64>,
    last_event_at_ms: Option<u64>,
}

impl Sample {
    pub(crate) fn since(&self) -> u64 {
        self.started_at_ms
            .max(self.last_output_at_ms.unwrap_or(0))
            .max(self.last_event_at_ms.unwrap_or(0))
    }
}

pub(crate) async fn sample(
    conn: &mut PgConnection,
    state: &AppState,
    attempt: Uuid,
    policy: &ExecutionPolicy,
    now: u64,
) -> Result<Option<Sample>, AppError> {
    if state.store.admission.telemetry_degraded(policy.grace_ms) {
        return Ok(None);
    }
    let cutoff = now.saturating_sub(state.config.workers.offline_after_secs.saturating_mul(1000));
    let row = sqlx::query(
        "SELECT n.id AS node_id,(extract(epoch FROM n.last_seen_at)*1000)::bigint AS heartbeat_ms,
         performance_started_at(s.receipt_bytes) AS started_ms,
         t.terminal_id IS NOT NULL AS terminal, NULLIF(t.last_output_at_ms,0) AS output_ms,
         event.recorded_at_ms AS event_ms,
         o.source_id IS NOT NULL AS transcript, r.source_id IS NOT NULL AS refused,
         COALESCE(event.record#>>'{body,kind,kind}'='gap',FALSE) AS gap
         FROM execution_attempts a JOIN profiled_authority_hot h USING(attempt_id)
         JOIN profiled_launches l USING(attempt_id) JOIN profiled_started_receipts s USING(attempt_id)
         JOIN nodes n ON n.id=a.node_id JOIN execution_nodes x ON x.node_id=n.id
         JOIN observation_active_transports transport ON transport.node_id=n.id
         LEFT JOIN terminal_sessions t ON t.attempt_id=a.attempt_id AND t.node_id=n.id
            AND t.session_id=a.session_id AND t.boot_id::text=l.launch_binding#>>'{session,boot_id}'
         LEFT JOIN LATERAL (SELECT node_id,source_id,generation FROM observation_sources
            WHERE attempt_id=$1 ORDER BY generation DESC LIMIT 1) o ON true
         LEFT JOIN observation_source_refusals r
            ON (r.node_id,r.source_id,r.generation)=(o.node_id,o.source_id,o.generation)
         LEFT JOIN LATERAL (SELECT recorded_at_ms,record FROM observation_events WHERE attempt_id=$1
            ORDER BY recorded_at_ms DESC,sequence DESC LIMIT 1) event ON true
         WHERE a.attempt_id=$1 AND a.holds_task AND h.state->>'status'='granted'
           AND h.state#>>'{stop,kind}'='running' AND n.revoked_at IS NULL
           AND x.state#>>'{identity,boot_id}'=l.launch_binding#>>'{session,boot_id}'
           AND (extract(epoch FROM n.last_seen_at)*1000)::bigint BETWEEN $2 AND $3
           AND NOT EXISTS(SELECT 1 FROM stall_quarantines q0 WHERE q0.attempt_id=$1)
           AND NOT EXISTS(SELECT 1 FROM task_holds_current h2 WHERE h2.task_id=a.task_id)
           AND NOT EXISTS(SELECT 1 FROM agent_waits w WHERE w.attempt_id=$1
                          AND w.phase<>'terminal' AND w.deadline_ms>$3)
           AND NOT EXISTS(SELECT 1 FROM question_decisions q WHERE q.attempt_id=$1
                          AND q.state='pending' AND q.expires_at_ms>$3)",
    )
    .bind(attempt)
    .bind(cutoff as i64)
    .bind(now as i64)
    .fetch_optional(conn)
    .await
    .map_err(db)?;
    Ok(row.and_then(|r| {
        if r.get::<bool, _>("refused") {
            return None;
        }
        let ms = |c| u64::try_from(r.get::<Option<i64>, _>(c)?).ok();
        let started_at_ms = ms("started_ms")?;
        let heartbeat_at_ms = ms("heartbeat_ms").filter(|&at| at >= started_at_ms)?;
        let source = if r.get::<bool, _>("terminal") {
            "terminal_output"
        } else if r.get::<bool, _>("gap") {
            return None;
        } else if r.get::<bool, _>("transcript") {
            "transcript"
        } else {
            "worker_heartbeat"
        };
        Some(Sample {
            source,
            node_id: r.get("node_id"),
            started_at_ms,
            heartbeat_at_ms,
            last_output_at_ms: ms("output_ms"),
            last_event_at_ms: ms("event_ms"),
        })
    }))
}

/// Called while cancellation owns the attempt locks: whether the attempt is
/// still silent, so the stop goes ahead. B4 verifies the stopped work and the
/// offer path replaces it from its retained source. With `hold` (the lineage's
/// replacement ceiling is spent) the quarantine and the task's hold commit with
/// the stop request instead.
pub(crate) async fn confirm(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    state: &AppState,
    target: &Target,
    action: Uuid,
    (policy, now, hold): (&ExecutionPolicy, u64, bool),
) -> Result<bool, AppError> {
    let bound = policy.silence_bound_ms;
    let Some(sample) = sample(tx, state, target.attempt_id, policy, now)
        .await?
        .filter(|sample| now.saturating_sub(sample.since()) >= bound)
    else {
        return Ok(false);
    };
    if quota::blocked(tx, state, sample.node_id, policy.grace_ms)
        .await
        .map_err(db)?
        || ports::input_state(tx, target.attempt_id).await?
            == super::evidence::InputState::HumanControlled
    {
        return Ok(false);
    }
    if !hold {
        tracing::warn!(attempt = %target.attempt_id, task = %target.task_id,
            observation = %json!(sample), silence_bound_ms = bound,
            "silent attempt stopped; its task is offered again once the stop is proven");
        return Ok(true);
    }
    let held = json!({"observation": sample, "silence_bound_ms": bound,
                      "task_claim": target.attempt_id, "workspace_id": target.workspace_id});
    sqlx::query("INSERT INTO stall_quarantines(attempt_id,lineage_id,reason,escalation,held,action_id,created_at_ms) VALUES($1,$2,$3,'owner',$4,$5,$6)")
        .bind(target.attempt_id).bind(target.task_id).bind(HARNESS_SILENCE)
        .bind(held).bind(action).bind(now as i64).execute(&mut **tx).await.map_err(db)?;
    let seen = aq_machine_control::holds::attempts_in(tx, target.task_id)
        .await
        .map_err(crate::machine_api::mapped)?;
    let decision = aq_machine_control::holds::Decision {
        project: target.project_id,
        task: target.task_id,
        reason: "stall_quarantined",
        seen,
        attempt: Some(target.attempt_id),
    };
    aq_machine_control::holds::note(tx, &decision, None, (state.clock)())
        .await
        .map_err(crate::machine_api::mapped)?;
    Ok(true)
}
