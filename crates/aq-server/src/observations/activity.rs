//! `attempt.activity`: a bounded read of one project's own task attempts for
//! its supervisor, before it nudges or stops a session that looks stalled.
//!
//! Every attempt is selected by its launch's project (the same ownership as
//! `attempt.cancel` and `task.route.history`), so another project's attempt,
//! a manual session and a task none of this project's launches ran are never
//! read. Activity comes from the observation ledger with the stall ladder's
//! own windows. Terminal peer contact and output time are reported apart:
//! peer contact proves a connected worker, never provider progress. Output
//! never changes the `assessment`; live peer contact only turns missing
//! telemetry into `running_unobserved`. No terminal bytes, message bodies,
//! question text or credentials are read.
use super::*;
use crate::{
    authz::RequireOwner,
    error::{AppError, db},
    stall::{freshness as window, policy::ExecutionPolicy},
};
use axum::extract::{Path, Query, State};
use std::collections::HashMap;

/// Attempts in one read at most; the default is 20.
pub const MAX_ATTEMPTS: u32 = 50;
/// Declared waits reported per attempt at most.
const MAX_WAITS: usize = 8;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ActivityQuery {
    /// One attempt; refused as not found unless this project launched it.
    attempt_id: Option<Uuid>,
    /// The attempts of one task, newest first, the stopped ones included.
    task_id: Option<Uuid>,
    limit: Option<u32>,
}

/// Without a filter: the attempts that hold a task now. With `task_id`: that
/// task's attempts, so a stop can be followed to its replacement's start.
const ATTEMPTS: &str = "SELECT e.attempt_id,e.task_id,e.session_id,e.node_id,e.holds_task,\
 a.s->>'status' AS status,a.s#>>'{stop,kind}' AS stop,\
 COALESCE((a.s#>>'{grant,expires_at_ms}')::bigint,(a.s->>'grant_expires_at_ms')::bigint) AS grant_expires_ms,\
 (convert_from(sr.receipt_bytes,'UTF8')::jsonb->>'recorded_at_ms')::bigint AS started_ms,\
 (convert_from(st.receipt_bytes,'UTF8')::jsonb->>'recorded_at_ms')::bigint AS stopped_ms,\
 c.recorded_at_ms AS cancel_requested_ms,d.attempt_id IS NOT NULL AS abandoned,\
 (b.binding->>'generation')::bigint AS generation,COALESCE(NOT b.revoked,FALSE) AS mailbox,\
 t.observed_at_ms AS peer_ms,NULLIF(t.last_output_at_ms,0) AS output_ms,\
 (extract(epoch FROM n.last_seen_at)*1000)::bigint AS worker_seen_ms,n.machine_key,slots.slot,\
 l.launch_binding#>>'{session,boot_id}' AS launch_boot_id,\
 se.rung,ns.count AS nudges,ns.last_ms AS nudged_ms,ns.inbox_only AS nudge_inbox_only,\
 r.attempt_id AS replacement_id,r.started_ms AS replacement_started_ms,r.holds_task AS replacement_holds,\
 rf.reason AS refusal_reason,rf.refused_at_ms AS refused_ms \
 FROM execution_attempts e \
 JOIN profiled_launches l ON l.attempt_id=e.attempt_id \
 JOIN admission_source_observations o ON o.observation_id=l.source_observation_id \
 JOIN nodes n ON n.id=e.node_id \
 LEFT JOIN execution_attempt_slots slots ON slots.attempt_id=e.attempt_id AND slots.node_id=e.node_id \
 LEFT JOIN profiled_authority_hot h ON h.attempt_id=e.attempt_id \
 CROSS JOIN LATERAL (SELECT COALESCE(h.state,e.state) AS s) a \
 LEFT JOIN profiled_started_receipts sr ON sr.attempt_id=e.attempt_id \
 LEFT JOIN profiled_stopped_receipts st ON st.attempt_id=e.attempt_id \
 LEFT JOIN profiled_cancellations c ON c.attempt_id=e.attempt_id \
 LEFT JOIN profiled_stopped_dispositions d ON d.attempt_id=e.attempt_id \
 LEFT JOIN agent_launch_bindings b ON b.attempt_id=e.attempt_id \
 LEFT JOIN terminal_sessions t ON t.attempt_id=e.attempt_id AND t.session_id=e.session_id \
 LEFT JOIN stall_episodes se ON se.attempt_id=e.attempt_id \
 LEFT JOIN LATERAL (SELECT count(*) AS count,max(created_at_ms) AS last_ms,\
 (array_agg(inbox_only ORDER BY created_at_ms DESC))[1] AS inbox_only \
 FROM stall_nudges WHERE attempt_id=e.attempt_id) ns ON TRUE \
 LEFT JOIN LATERAL (SELECT x.attempt_id,x.holds_task,\
 (convert_from(xr.receipt_bytes,'UTF8')::jsonb->>'recorded_at_ms')::bigint AS started_ms \
 FROM execution_attempts x \
 JOIN profiled_launches xl ON xl.attempt_id=x.attempt_id \
 JOIN admission_source_observations xo ON xo.observation_id=xl.source_observation_id \
 LEFT JOIN profiled_started_receipts xr ON xr.attempt_id=x.attempt_id \
 WHERE NOT e.holds_task AND x.task_id=e.task_id AND x.attempt_id<>e.attempt_id \
 AND COALESCE(xl.execution_spec#>>'{lifecycle,project_id}',xo.project_id::text)=$1 \
 AND (x.holds_task OR (convert_from(xr.receipt_bytes,'UTF8')::jsonb->>'recorded_at_ms')::bigint>\
 COALESCE((convert_from(sr.receipt_bytes,'UTF8')::jsonb->>'recorded_at_ms')::bigint,0)) \
 ORDER BY x.holds_task DESC,started_ms DESC NULLS LAST LIMIT 1) r ON TRUE \
 LEFT JOIN LATERAL (SELECT x.reason,x.refused_at_ms FROM observation_source_refusals x \
 JOIN observation_sources xs USING(node_id,source_id,generation) WHERE xs.attempt_id=e.attempt_id \
 AND xs.generation=(SELECT max(g.generation) FROM observation_sources g WHERE g.attempt_id=e.attempt_id) \
 ORDER BY x.refused_at_ms DESC,x.sequence DESC LIMIT 1) rf ON TRUE \
 WHERE COALESCE(l.execution_spec#>>'{lifecycle,project_id}',o.project_id::text)=$1 \
 AND ($2::uuid IS NULL OR e.attempt_id=$2) AND ($3::uuid IS NULL OR e.task_id=$3) \
 AND (e.holds_task OR $2::uuid IS NOT NULL OR $3::uuid IS NOT NULL) \
 ORDER BY e.holds_task DESC,started_ms DESC NULLS FIRST,e.attempt_id LIMIT $4";

/// Agent waits still open and owner questions still pending; never their
/// predicate snapshot or question text.
const WAITS: &str = "SELECT attempt_id,'agent_wait' AS kind,wait_id AS id,wait_id,phase AS state,\
 deadline_ms AS due_ms,created_at_ms FROM agent_waits WHERE attempt_id=ANY($1) AND phase<>'terminal' \
 UNION ALL SELECT attempt_id,'owner_question',decision_id,wait_id,state,expires_at_ms,created_at_ms \
 FROM question_decisions WHERE attempt_id=ANY($1) AND state='pending' \
 ORDER BY created_at_ms DESC LIMIT 512";

pub(super) async fn read(
    State(state): State<AppState>,
    RequireOwner(_): RequireOwner,
    Path(project): Path<Uuid>,
    Query(query): Query<ActivityQuery>,
) -> std::result::Result<axum::Json<Value>, AppError> {
    let limit = query.limit.unwrap_or(20);
    if !(1..=MAX_ATTEMPTS).contains(&limit) {
        return Err(AppError::BadRequest(format!(
            "limit must be between 1 and {MAX_ATTEMPTS}"
        )));
    }
    let pool = &state.store.pool;
    let known: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM project_execution_bindings WHERE project_id=$1)",
    )
    .bind(project)
    .fetch_one(pool)
    .await
    .map_err(db)?;
    if !known {
        return Err(AppError::NotFound("project not found".into()));
    }
    let mut rows = sqlx::query(ATTEMPTS)
        .bind(project.to_string())
        .bind(query.attempt_id)
        .bind(query.task_id)
        .bind(i64::from(limit) + 1)
        .fetch_all(pool)
        .await
        .map_err(db)?;
    if query.attempt_id.is_some() && rows.is_empty() {
        // Another project's attempt, a manual session or no attempt at all.
        return Err(AppError::NotFound(
            "attempt not found in this project".into(),
        ));
    }
    let truncated = rows.len() > limit as usize;
    rows.truncate(limit as usize);
    let attempts: Vec<Uuid> = rows.iter().map(|r| r.get("attempt_id")).collect();
    let sessions: Vec<Uuid> = rows.iter().map(|r| r.get("session_id")).collect();
    let facts = super::freshness(pool, &sessions).await.map_err(db)?;
    let mut waits: HashMap<Uuid, Vec<Value>> = HashMap::new();
    for w in sqlx::query(WAITS)
        .bind(&attempts)
        .fetch_all(pool)
        .await
        .map_err(db)?
    {
        let entry = waits.entry(w.get("attempt_id")).or_default();
        if entry.len() < MAX_WAITS {
            entry.push(json!({"kind":w.get::<String,_>("kind"),"id":w.get::<Uuid,_>("id"),
                "wait_id":w.get::<Uuid,_>("wait_id"),"state":w.get::<String,_>("state"),
                "due_at_ms":w.get::<i64,_>("due_ms"),"created_at_ms":w.get::<i64,_>("created_at_ms")}));
        }
    }
    let now = u64::try_from((state.clock)().timestamp_millis()).unwrap_or(0);
    let policy = crate::stall::settings::windows(&state).await;
    let recently_refused = state.store.admission.telemetry_degraded(policy.grace_ms);
    let items: Vec<Value> = rows
        .iter()
        .map(|row| {
            let session: Uuid = row.get("session_id");
            let facts = facts.get(&session).copied().unwrap_or_default();
            let attempt: Uuid = row.get("attempt_id");
            let waits = waits.remove(&attempt).unwrap_or_default();
            let refusal = state.store.admission.attempt_refusal(attempt);
            let mut entry = item(row, (&facts, waits), (&policy, now, recently_refused));
            entry["activity"]["telemetry_ingress_refusal"] = json!(refusal);
            entry
        })
        .collect();
    Ok(axum::Json(json!({
        "project_id": project,
        "observed_at_ms": now,
        "windows": {"evidence_window_ms": policy.evidence_window_ms, "grace_ms": policy.grace_ms},
        "attempts": items,
        "truncated": truncated,
    })))
}

/// What the evidence supports, from provider observations and declared waits.
/// Peer contact and terminal output never make a session `working`. A live
/// terminal peer only tells missing telemetry apart: `running_unobserved` is a
/// connected worker still relaying the attempt whose provider telemetry is
/// absent, which is a monitoring gap, not a stall; `telemetry_missing` has no
/// recent peer contact either.
fn assessment(
    facts: &window::Facts,
    state: window::State,
    (stopped, waiting, peer_live): (bool, bool, bool),
    (policy, now): (&ExecutionPolicy, u64),
) -> (&'static str, &'static str) {
    let telemetry = match (state, facts.last_observation_ms) {
        (window::State::Degraded, _) => "degraded",
        (_, None) => "missing",
        (_, Some(at)) if now.saturating_sub(at) > policy.grace_ms => "expired",
        _ => "fresh",
    };
    let assessment = if facts.ended || stopped {
        "ended"
    } else if state == window::State::Working {
        "working"
    } else if waiting {
        "declared_wait"
    } else if state == window::State::Degraded {
        "telemetry_degraded"
    } else if state == window::State::Quiet {
        "quiet"
    } else if peer_live {
        "running_unobserved"
    } else {
        "telemetry_missing"
    };
    (assessment, telemetry)
}

fn item(
    row: &sqlx::postgres::PgRow,
    (facts, waits): (&window::Facts, Vec<Value>),
    (policy, now, recently_refused): (&ExecutionPolicy, u64, bool),
) -> Value {
    let ms = |c: &str| {
        row.get::<Option<i64>, _>(c)
            .and_then(|v| u64::try_from(v).ok())
    };
    let age = |at: Option<u64>| at.map(|at| now.saturating_sub(at));
    let open_wait = waits
        .iter()
        .any(|w| w["due_at_ms"].as_u64().is_some_and(|due| due > now));
    let stopped = ms("stopped_ms").is_some();
    // Within the grace window the ladder gives observations: the worker is
    // still relaying this attempt's terminal.
    let peer_live = ms("peer_ms").is_some_and(|at| now.saturating_sub(at) <= policy.grace_ms);
    let (state, reason) = window::state_with_ingress(facts, policy, now, recently_refused);
    let flags = (stopped, open_wait, peer_live);
    let (assessment, telemetry) = assessment(facts, state, flags, (policy, now));
    // The newest source generation's durable refusal (parser, provenance,
    // binding): its records were dropped at ingest, so no event will arrive.
    let refusal = row
        .get::<Option<String>, _>("refusal_reason")
        .map(|reason| json!({"reason": reason, "refused_at_ms": ms("refused_ms")}));
    let output = ms("output_ms");
    let replacement = row.get::<Option<Uuid>, _>("replacement_id").map(|id| {
        json!({"attempt_id":id,"holds_task":row.get::<Option<bool>,_>("replacement_holds"),
            "started_at_ms":ms("replacement_started_ms")})
    });
    json!({
        "attempt_id": row.get::<Uuid, _>("attempt_id"),
        "task_id": row.get::<Uuid, _>("task_id"),
        "session_id": row.get::<Uuid, _>("session_id"),
        "assignment_generation": ms("generation"),
        "mailbox": row.get::<bool, _>("mailbox"),
        "holds_task": row.get::<bool, _>("holds_task"),
        "status": row.get::<Option<String>, _>("status"),
        "stop": row.get::<Option<String>, _>("stop"),
        "started_at_ms": ms("started_ms"),
        "grant_expires_at_ms": ms("grant_expires_ms"),
        "worker": {"node_id": row.get::<Uuid, _>("node_id"),
            "machine_key": row.get::<Option<String>, _>("machine_key"),
            "slot": row.get::<Option<i32>, _>("slot"),
            "boot_id": row.get::<Option<String>, _>("launch_boot_id"),
            "last_seen_at_ms": ms("worker_seen_ms")},
        "assessment": assessment,
        "activity": {
            "state": state.as_str(),
            "reason": reason,
            "telemetry": telemetry,
            "observation_source": facts.enrolled,
            "observation_refusal": refusal,
            "last_progress_at_ms": facts.last_progress_ms,
            "progress_age_ms": age(facts.last_progress_ms),
            "last_observation_at_ms": facts.last_observation_ms,
            "observation_age_ms": age(facts.last_observation_ms),
            "last_output_at_ms": output,
            "output_age_ms": age(output),
            "output_recent": output.is_some_and(|at| now.saturating_sub(at) <= policy.evidence_window_ms),
            "peer_seen_at_ms": ms("peer_ms"),
            "peer_age_ms": age(ms("peer_ms")),
            "peer_live": peer_live,
        },
        "declared_waits": waits,
        "recovery": {
            "stall_rung": row.get::<Option<String>, _>("rung"),
            "nudges": ms("nudges").unwrap_or(0),
            "last_nudge_at_ms": ms("nudged_ms"),
            "last_nudge_inbox_only": row.get::<Option<bool>, _>("nudge_inbox_only"),
            "cancel_requested_at_ms": ms("cancel_requested_ms"),
            "stopped_at_ms": ms("stopped_ms"),
            "abandoned": row.get::<bool, _>("abandoned"),
        },
        "replacement": replacement,
    })
}
