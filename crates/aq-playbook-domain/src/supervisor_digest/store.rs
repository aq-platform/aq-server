//! The digest's source rows and its tick. The tick runs beside the hold sweep
//! (`aq-server` `row_retention.rs`): each enabled supervisor whose last digest
//! is `digest_interval_ms` old gets a new one composed, and delivered to its
//! inbox unless [`should_deliver`] says the digest would only repeat the last one.
use super::*;
use crate::Error;
use sqlx::{Acquire, PgPool, Postgres, Row, Transaction, postgres::PgRow};
use std::fmt::Debug;

/// Rows read per source, oldest or largest first.
pub(super) const ROWS: i64 = 256;
/// A playbook operation status that is a failure of its step.
const FAILED: [&str; 6] = [
    "failed",
    "refused",
    "infrastructure_failure",
    "timeout",
    "conflict",
    "not_mergeable",
];

/// Attempts that hold their task, started, and have neither stopped nor a
/// hold, with their newest progress: a semantic progress event, a command or
/// the start. `{progress}` is the stall ladder's own predicate. The refusal
/// columns are the newest refusal of the attempt's newest source generation
/// (a later generation enrolled after a catalog change starts clean).
const ACTIVE: &str = "
SELECT (l.execution_spec#>>'{lifecycle,project_id}')::uuid AS project_id,a.task_id,a.attempt_id,a.node_id,
 GREATEST(
  (SELECT max(e.recorded_at_ms) FROM observation_events e WHERE e.attempt_id=a.attempt_id AND {progress}),
  (SELECT max(c.recorded_at_ms) FROM command_audit c WHERE c.attempt_id=a.attempt_id),
  NULLIF(t.last_output_at_ms,0),
  performance_started_at(s.receipt_bytes)) AS active_at_ms,
 se.rung,EXISTS(SELECT 1 FROM observation_sources os WHERE os.attempt_id=a.attempt_id) AS observation_enrolled,
 COALESCE(n.revoked_at IS NULL AND x.state#>>'{identity,boot_id}'=l.launch_binding#>>'{session,boot_id}'
   AND (extract(epoch FROM n.last_seen_at)*1000)::bigint BETWEEN
       GREATEST($2,performance_started_at(s.receipt_bytes)) AND $3,FALSE) AS worker_heartbeating,
 rf.reason AS refusal_reason,rf.sequence AS refusal_sequence,rf.refused_at_ms
FROM execution_attempts a
JOIN profiled_launches l ON l.attempt_id=a.attempt_id
JOIN profiled_started_receipts s ON s.attempt_id=a.attempt_id
JOIN nodes n ON n.id=a.node_id
LEFT JOIN execution_nodes x ON x.node_id=n.id
LEFT JOIN terminal_sessions t ON t.attempt_id=a.attempt_id AND t.session_id=a.session_id
 AND t.node_id=n.id AND t.boot_id::text=l.launch_binding#>>'{session,boot_id}'
LEFT JOIN stall_episodes se ON se.attempt_id=a.attempt_id
LEFT JOIN LATERAL (
 SELECT x.reason,x.sequence,x.refused_at_ms
 FROM observation_source_refusals x JOIN observation_sources rs USING(node_id,source_id,generation)
 WHERE rs.attempt_id=a.attempt_id
  AND rs.generation=(SELECT max(g.generation) FROM observation_sources g WHERE g.attempt_id=a.attempt_id)
 ORDER BY x.refused_at_ms DESC,x.sequence DESC LIMIT 1) rf ON true
WHERE a.holds_task AND a.kind='profiled_v1' AND l.execution_spec#>>'{lifecycle,project_id}' IS NOT NULL
 AND NOT EXISTS(SELECT 1 FROM profiled_stopped_receipts x WHERE x.attempt_id=a.attempt_id)
 AND NOT EXISTS(SELECT 1 FROM task_holds_current h WHERE h.task_id=a.task_id)
ORDER BY active_at_ms NULLS FIRST,a.attempt_id LIMIT $1";

/// Failures since the last success. A released attempt's old refusals are
/// history, even when a new attempt holds the same task. Keep failures
/// without a matching attempt, including operations outside delivery.
const FAILURES: &str = "
SELECT n.project_id,o.command_name,o.subject_id,
 o.status||COALESCE(': '||(o.output->>'reason'),'') AS cause,
 count(*) AS failures,min(o.completed_at_ms) AS first_ms,max(o.completed_at_ms) AS last_ms
FROM playbook_host_operations o JOIN playbook_namespaces n ON n.namespace_id=o.namespace_id
WHERE o.status=ANY($1) AND o.completed_at_ms IS NOT NULL
 AND NOT EXISTS(SELECT 1 FROM execution_attempts a
  WHERE a.attempt_id::text=o.request#>>'{result_ready,attempt_id}' AND a.task_id::text=o.subject_id
  AND NOT a.holds_task)
 AND o.completed_at_ms>COALESCE((SELECT max(ok.completed_at_ms) FROM playbook_host_operations ok
  WHERE ok.namespace_id=o.namespace_id AND ok.command_name=o.command_name AND ok.subject_id=o.subject_id
  AND ok.status<>'running' AND NOT (ok.status=ANY($1))),0)
GROUP BY 1,2,3,4 HAVING count(*)>=$2 ORDER BY 5 DESC,6 LIMIT $3";

/// Playbook host operations running since `$2` or earlier, except those that
/// run for their task's lifetime.
const RUNNING: &str = "
SELECT n.project_id,o.operation_id,o.command_name,o.subject_id,o.status,o.created_at_ms,pr.url,pr.checks_state
FROM playbook_host_operations o JOIN playbook_namespaces n ON n.namespace_id=o.namespace_id
LEFT JOIN delivery_pull_requests pr ON pr.task_id::text=o.subject_id
WHERE o.status='running' AND NOT (o.command_name=ANY($1)) AND o.created_at_ms<=$2
ORDER BY o.created_at_ms,o.operation_id LIMIT $3";

/// Playbook admissions still pending or unknown since `$1` or earlier.
const ADMISSIONS: &str = "
SELECT n.project_id,a.request_id,n.name,a.status||COALESCE(' ('||a.held_reason||')','') AS status,a.created_at_ms
FROM playbook_admissions a JOIN playbook_namespaces n ON n.namespace_id=a.namespace_id
WHERE a.status IN ('pending','unknown') AND a.created_at_ms<=$1
ORDER BY a.created_at_ms,a.request_id LIMIT $2";

/// Every current hold, with the evidence that names its cause (as the
/// digest groups them).
const HOLDS: &str = "
SELECT w.project_id,w.task_id,w.attempt_id,w.reason,w.since_ms,p.report_id,p.report_revision,
 (SELECT h.comment_body FROM task_holds_current h WHERE h.task_id=w.task_id AND h.reason='paused') AS pause_message,
 CASE WHEN pr.checks_state='failed' THEN
  (SELECT string_agg(c,', ') FROM jsonb_array_elements_text(pr.checks_failed) c) END AS checks,
 CASE WHEN pr.checks_state='failed' THEN left(pr.checks_log_tail,4096) END AS log,
 convert_from(r.report_bytes,'UTF8')::jsonb->>'conclusion' AS conclusion
FROM (
 SELECT project_id,task_id,attempt_id,reason,since_ms,report_id FROM supervisor_hold_waits
 UNION ALL
 -- The follow-up view requires an attempt with no disposition; a task pause requires neither.
 SELECT h.project_id,h.task_id,h.attempt_id,h.reason,
  (extract(epoch FROM h.held_at)*1000)::bigint,NULL::uuid
 FROM task_holds_current h WHERE h.reason='paused'
  AND NOT EXISTS(SELECT 1 FROM supervisor_hold_waits w WHERE w.task_id=h.task_id)
) w
LEFT JOIN delivery_pull_requests pr ON pr.task_id=w.task_id
LEFT JOIN profiled_result_reports r ON r.attempt_id=w.attempt_id AND r.report_id=w.report_id
LEFT JOIN result_revision_pins p ON w.reason='policy' AND p.report_id=r.report_id
 AND p.task_id=w.task_id AND p.project_id=w.project_id AND p.report_revision=r.report_digest
WHERE w.project_id IS NOT NULL
ORDER BY since_ms,task_id LIMIT $1";

/// Playbooks whose saved text is not the text of their active run (`edited`
/// in the playbook library). A child has no text of its own.
const STALE_SOURCES: &str = "
SELECT s.id,s.project_id,s.updated_at_ms
FROM playbook_sources s JOIN playbook_authoring_runs r ON r.source_id=s.id AND r.active
WHERE s.deleted_at_ms IS NULL AND s.parent_source_id IS NULL AND r.source_digest<>
 'sha256:'||encode(sha256(convert_to(COALESCE(s.description_markdown,s.markdown),'UTF8')),'hex')
ORDER BY s.updated_at_ms,s.id LIMIT $1";

/// Attempts whose offer expired by `$1` without a start or a launch closure.
const UNSTARTED: &str = "
SELECT (l.execution_spec#>>'{lifecycle,project_id}')::uuid AS project_id,a.task_id,a.attempt_id,l.offer_expires_at_ms
FROM execution_attempts a JOIN profiled_launches l ON l.attempt_id=a.attempt_id
WHERE a.holds_task AND a.kind='profiled_v1' AND l.execution_spec#>>'{lifecycle,project_id}' IS NOT NULL
 AND l.offer_expires_at_ms<=$1
 AND NOT EXISTS(SELECT 1 FROM profiled_started_receipts s WHERE s.attempt_id=a.attempt_id)
 AND NOT EXISTS(SELECT 1 FROM profiled_launch_closures c WHERE c.attempt_id=a.attempt_id)
 AND NOT EXISTS(SELECT 1 FROM task_holds_current h WHERE h.task_id=a.task_id)
ORDER BY l.offer_expires_at_ms,a.attempt_id LIMIT $2";

/// The capacity sampler's minutes from `$1` to `$2`.
const CAPACITY: &str = "
SELECT f.minute_ms,f.ready_count,f.ready_by_project,
 COALESCE(sum(m.free_slots) FILTER (WHERE m.state='online'),0)::bigint AS free_slots,
 count(m.machine_id) FILTER (WHERE m.state='online' AND m.free_slots>0) AS idle_machines
FROM performance_fleet_minutes f LEFT JOIN performance_machine_minutes m ON m.minute_ms=f.minute_ms
WHERE f.minute_ms>=$1 AND f.minute_ms<=$2
GROUP BY f.minute_ms,f.ready_count,f.ready_by_project ORDER BY f.minute_ms";

/// Poll-decision counts in the latest recorded minute, with the distinct task
/// IDs whose decision with that reason spans the minute.
const WAITING: &str = "
SELECT m.reason,m.count,ARRAY(
 SELECT DISTINCT d.task_id FROM performance_scheduling_decisions d
 WHERE d.reason=m.reason AND d.last_seen_at_ms>=m.minute_ms AND d.first_seen_at_ms<m.minute_ms+60000
 AND d.task_id<>'00000000-0000-0000-0000-000000000000'::uuid ORDER BY d.task_id)
FROM performance_scheduling_minute m
WHERE m.reason<>'dropped_observation'
 AND m.minute_ms=(SELECT max(minute_ms) FROM performance_scheduling_minute WHERE minute_ms<=$1)
ORDER BY (m.reason='project_node_ineligible') DESC,m.count DESC,m.reason LIMIT 5";

/// Confirmed completions per project in ($1,$2] and ($2,$3], clocked as the
/// performance outcomes clock them.
const COMPLETIONS: &str = "
WITH c AS (
 SELECT p.project_id,s.updated_at_ms AS at_ms
 FROM profiled_auto_settlements s JOIN result_revision_pins p ON p.report_id=s.report_id
 WHERE s.disposition='confirmed' AND s.task_id=p.task_id AND s.updated_at_ms>$1 AND s.updated_at_ms<=$3
 UNION ALL
 SELECT (l.execution_spec#>>'{lifecycle,project_id}')::uuid,t.confirmed_at_ms
 FROM performance_pilot_completion_times t
 JOIN profiled_task_completions pc ON pc.operation_id=t.operation_id
 JOIN profiled_launches l ON l.attempt_id=pc.attempt_id
 WHERE t.confirmed_at_ms>$1 AND t.confirmed_at_ms<=$3)
SELECT project_id,count(*) FILTER (WHERE at_ms>$2) AS recent,count(*) FILTER (WHERE at_ms<=$2) AS baseline
FROM c WHERE project_id IS NOT NULL GROUP BY project_id ORDER BY project_id";

/// Every enabled supervisor with its session, unread delivered mail, newest
/// command, and since when its digests carry the same non-empty finding set.
const SUPERVISORS: &str = "
SELECT i.conversation_id,i.project_id,COALESCE(p.label,'global') AS label,c.actor_id,
 s.phase,s.heartbeat_at_ms,COALESCE(s.restarts,0) AS restarts,s.last_error,
 (SELECT min(m.created_at_ms) FROM mailbox_messages m WHERE m.thread_id=i.inbox_id AND m.cursor<=s.inbox_cursor
  AND (m.sender->>'kind' IS DISTINCT FROM 'system' OR m.sender->>'component' IS DISTINCT FROM 'delivery_wait')
  AND NOT EXISTS(SELECT 1 FROM supervisor_inbox_receipts r WHERE r.message_id=m.message_id)) AS unread_since_ms,
 (SELECT max(a.recorded_at_ms) FROM command_audit a WHERE a.caller_kind='supervisor' AND a.caller_id=c.actor_id) AS last_command_ms,
 d.unchanged_since_ms
FROM supervisor_conversation_ids i JOIN supervisor_controls c ON c.conversation_id=i.conversation_id
LEFT JOIN project_supervisor_conversations p ON p.conversation_id=i.conversation_id
LEFT JOIN supervisor_sessions s ON s.conversation_id=i.conversation_id
LEFT JOIN LATERAL (
 SELECT min(x.composed_at_ms) AS unchanged_since_ms
 FROM (SELECT findings_digest,findings FROM supervisor_digests WHERE conversation_id=i.conversation_id
       ORDER BY composed_at_ms DESC LIMIT 1) newest
 JOIN supervisor_digests x ON x.conversation_id=i.conversation_id AND x.findings_digest=newest.findings_digest
 WHERE jsonb_array_length(newest.findings)>0
  AND x.composed_at_ms>COALESCE((SELECT max(y.composed_at_ms) FROM supervisor_digests y
   WHERE y.conversation_id=i.conversation_id AND y.findings_digest<>newest.findings_digest),0)
) d ON true
WHERE c.enabled
ORDER BY i.project_id NULLS FIRST,i.conversation_id";

/// Retries of one task by one supervisor actor since the task's newest result.
const RETRIES: &str = "
SELECT r.project_id,r.task_id,a.caller_id,count(DISTINCT a.operation_id) AS retries,max(a.recorded_at_ms) AS last_ms
FROM command_audit a JOIN owner_task_retry_intents r ON r.operation_id=a.operation_id
WHERE a.caller_kind='supervisor' AND a.command='task.retry' AND a.decision='allow'
 AND a.recorded_at_ms>COALESCE((SELECT max(p.submitted_at_ms) FROM result_revision_pins p WHERE p.task_id=r.task_id),0)
GROUP BY 1,2,3 HAVING count(DISTINCT a.operation_id)>=$1 ORDER BY 4 DESC,5 LIMIT $2";

/// Enabled supervisors with no digest composed after `$1`.
const DUE: &str = "
SELECT i.conversation_id,i.project_id FROM supervisor_conversation_ids i
JOIN supervisor_controls c ON c.conversation_id=i.conversation_id
WHERE c.enabled AND NOT EXISTS(SELECT 1 FROM supervisor_digests d
 WHERE d.conversation_id=i.conversation_id AND d.composed_at_ms>$1)
ORDER BY i.project_id NULLS LAST,i.conversation_id";

/// Each supervisor keeps its newest `$1` digests.
const RETAIN: &str = "
DELETE FROM supervisor_digests d USING (
 SELECT conversation_id,composed_at_ms,
  row_number() OVER (PARTITION BY conversation_id ORDER BY composed_at_ms DESC) AS n
 FROM supervisor_digests) old
WHERE d.conversation_id=old.conversation_id AND d.composed_at_ms=old.composed_at_ms AND old.n>$1";

fn count(row: &PgRow, column: &str) -> std::result::Result<u64, sqlx::Error> {
    Ok(u64::try_from(row.try_get::<i64, _>(column)?).unwrap_or(0))
}

fn bound(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

/// The source rows of every signal at `now`, read in one snapshot.
pub async fn gather(
    pool: &PgPool,
    now: i64,
    limits: &SupervisorLimits,
    worker_scope: WorkerScope<'_>,
) -> Result<Sources> {
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await?;
    // A dedicated reporting pool can impose a tighter session budget.
    sqlx::query(
        "SELECT set_config('statement_timeout',
            LEAST(COALESCE(NULLIF(setting::int, 0), 10000), 10000)::text, true)
         FROM pg_settings WHERE name = 'statement_timeout'",
    )
    .execute(&mut *tx)
    .await?;
    let db = &mut *tx;
    let active = ACTIVE.replace("{progress}", aq_stall_ladder::evidence::PROGRESS_SQL);
    let active = sqlx::query(&active)
        .bind(ROWS)
        .bind(now.saturating_sub(bound(worker_scope.offline_after_secs.saturating_mul(1000))))
        .bind(now)
        .try_map(|row: PgRow| {
            Ok(ActiveAttempt {
                project: row.try_get("project_id")?,
                task: row.try_get("task_id")?,
                attempt: row.try_get("attempt_id")?,
                node: row.try_get("node_id")?,
                active_at_ms: row.try_get::<Option<i64>, _>("active_at_ms")?.unwrap_or(0),
                stall_rung: row.try_get("rung")?,
                observation_enrolled: row.try_get("observation_enrolled")?,
                worker_heartbeating: row.try_get("worker_heartbeating")?,
                observation_refusal: match row.try_get::<Option<String>, _>("refusal_reason")? {
                    Some(reason) => Some(ObservationRefusal {
                        reason,
                        sequence: row.try_get("refusal_sequence")?,
                        refused_at_ms: row.try_get("refused_at_ms")?,
                    }),
                    None => None,
                },
            })
        })
        .fetch_all(&mut *db)
        .await?;
    let active_nodes: Vec<_> = active.iter().map(|attempt| attempt.node).collect();
    let observation_quota =
        aq_row_retention::observation_quota::pressure(db, &active_nodes).await?;
    let failures = sqlx::query(FAILURES)
        .bind(&FAILED[..])
        .bind(bound(limits.digest_repeat_failures))
        .bind(ROWS)
        .try_map(|row: PgRow| {
            Ok(StepFailures {
                project: row.try_get("project_id")?,
                step: row.try_get("command_name")?,
                subject: row.try_get("subject_id")?,
                cause: row.try_get("cause")?,
                count: count(&row, "failures")?,
                first_ms: row.try_get("first_ms")?,
                last_ms: row.try_get("last_ms")?,
            })
        })
        .fetch_all(&mut *db)
        .await?;
    let running_since = now.saturating_sub(bound(limits.digest_operation_running_ms));
    let mut running = sqlx::query(RUNNING)
        .bind(&LIFETIME_COMMANDS[..])
        .bind(running_since)
        .bind(ROWS)
        .try_map(|row: PgRow| {
            Ok(RunningOperation {
                project: row.try_get("project_id")?,
                operation: row.try_get("operation_id")?,
                command: row.try_get("command_name")?,
                subject: row.try_get("subject_id")?,
                status: row.try_get("status")?,
                since_ms: row.try_get("created_at_ms")?,
                pull_request: row.try_get("url")?,
                checks_state: row.try_get("checks_state")?,
            })
        })
        .fetch_all(&mut *db)
        .await?;
    running.extend(
        sqlx::query(ADMISSIONS)
            .bind(running_since)
            .bind(ROWS)
            .try_map(|row: PgRow| {
                Ok(RunningOperation {
                    project: row.try_get("project_id")?,
                    operation: row.try_get("request_id")?,
                    command: "playbook.admission".into(),
                    subject: row.try_get("name")?,
                    status: row.try_get("status")?,
                    since_ms: row.try_get("created_at_ms")?,
                    pull_request: None,
                    checks_state: None,
                })
            })
            .fetch_all(&mut *db)
            .await?,
    );
    let holds = sqlx::query(HOLDS)
        .bind(ROWS)
        .try_map(|row: PgRow| {
            let (cause, sample) = super::cause(
                row.try_get("checks")?,
                row.try_get("log")?,
                row.try_get("conclusion")?,
            );
            let project = row.try_get("project_id")?;
            let report = row
                .try_get::<Option<Uuid>, _>("report_id")?
                .zip(row.try_get::<Option<String>, _>("report_revision")?)
                .map(|(id, revision)| PolicyReport::new(project, id, &revision, sample));
            Ok(Hold {
                report,
                project,
                task: row.try_get("task_id")?,
                attempt: row.try_get("attempt_id")?,
                reason: row.try_get("reason")?,
                cause: row.try_get::<Option<String>, _>("pause_message")?.or(cause),
                since_ms: row.try_get("since_ms")?,
            })
        })
        .fetch_all(&mut *db)
        .await?;
    let no_progress = bound(limits.digest_no_progress_ms);
    let unstarted = sqlx::query(UNSTARTED)
        .bind(now.saturating_sub(no_progress))
        .bind(ROWS)
        .try_map(|row: PgRow| {
            Ok(UnstartedOffer {
                project: row.try_get("project_id")?,
                task: row.try_get("task_id")?,
                attempt: row.try_get("attempt_id")?,
                expired_at_ms: row.try_get("offer_expires_at_ms")?,
            })
        })
        .fetch_all(&mut *db)
        .await?;
    let capacity = sqlx::query(CAPACITY)
        .bind(
            now.saturating_sub(no_progress)
                .saturating_sub(2 * MINUTE_MS),
        )
        .bind(now)
        .try_map(|row: PgRow| {
            Ok(CapacityMinute {
                minute_ms: row.try_get("minute_ms")?,
                ready: row.try_get("ready_count")?,
                ready_by_project: row
                    .try_get::<sqlx::types::Json<BTreeMap<Uuid, i64>>, _>("ready_by_project")?
                    .0,
                free_slots: row.try_get("free_slots")?,
                idle_machines: row.try_get("idle_machines")?,
            })
        })
        .fetch_all(&mut *db)
        .await?;
    let context_truncated = sqlx::query_as(
        "SELECT project_id,task_id,recorded_at_ms FROM task_offer_refusals
         WHERE refusal->>'code'='context_truncated'
         ORDER BY recorded_at_ms,task_id LIMIT $1",
    )
    .bind(ROWS)
    .fetch_all(&mut *db)
    .await?;
    #[cfg(feature = "project_environments")]
    let environments = environment_observations(db, worker_scope, now).await?;
    #[cfg(not(feature = "project_environments"))]
    let _ = worker_scope;
    let waiting = sqlx::query_as(WAITING)
        .bind(now)
        .fetch_all(&mut *db)
        .await?;
    let recent = now.saturating_sub(HOUR_MS);
    let completions = sqlx::query(COMPLETIONS)
        .bind(recent.saturating_sub(bound(limits.digest_throughput_window_ms)))
        .bind(recent)
        .bind(now)
        .try_map(|row: PgRow| {
            Ok(Completions {
                project: row.try_get("project_id")?,
                recent: count(&row, "recent")?,
                baseline: count(&row, "baseline")?,
            })
        })
        .fetch_all(&mut *db)
        .await?;
    let supervisors = sqlx::query(SUPERVISORS)
        .try_map(|row: PgRow| {
            Ok(SupervisorState {
                conversation: row.try_get("conversation_id")?,
                project: row.try_get("project_id")?,
                label: row.try_get("label")?,
                actor: row.try_get("actor_id")?,
                phase: row.try_get("phase")?,
                heartbeat_at_ms: row.try_get("heartbeat_at_ms")?,
                restarts: count(&row, "restarts")?,
                last_error: row.try_get("last_error")?,
                unread_since_ms: row.try_get("unread_since_ms")?,
                unchanged_since_ms: row.try_get("unchanged_since_ms")?,
                last_command_ms: row.try_get("last_command_ms")?,
            })
        })
        .fetch_all(&mut *db)
        .await?;
    let retries = sqlx::query(RETRIES)
        .bind(bound(limits.digest_repeat_overrides))
        .bind(ROWS)
        .try_map(|row: PgRow| {
            Ok(SupervisorRetries {
                project: row.try_get("project_id")?,
                task: row.try_get("task_id")?,
                actor: row.try_get("caller_id")?,
                count: count(&row, "retries")?,
                last_ms: row.try_get("last_ms")?,
            })
        })
        .fetch_all(&mut *db)
        .await?;
    let default_branch_checks = sqlx::query(
        "SELECT project_id,head,observed_at_ms,state,failing,merged_by_task,red_since_ms FROM default_branch_checks ORDER BY project_id,observed_at_ms,head",
    ).try_map(|row: PgRow| {
        Ok(aq_delivery::default_branch_checks::Observation {
            project_id: row.try_get("project_id")?,
            head: row.try_get("head")?,
            observed_at_ms: row.try_get("observed_at_ms")?,
            state: row.try_get("state")?,
            failing: row.try_get("failing")?,
            merged_by_task: row.try_get("merged_by_task")?,
            red_since_ms: row.try_get("red_since_ms")?,
        })
    }).fetch_all(&mut *db).await?;
    let credentials = sqlx::query("SELECT provider,account_reference,reason,marked_at_ms FROM credential_login_states ORDER BY marked_at_ms,provider,account_reference LIMIT 32")
        .try_map(|row: PgRow| {
            Ok(CredentialNeedsReload {
                provider: row.try_get("provider")?,
                account_reference: row.try_get("account_reference")?,
                reason: row.try_get("reason")?,
                since_ms: row.try_get("marked_at_ms")?,
            })
        })
        .fetch_all(&mut *db)
        .await?;
    let stale_sources = sqlx::query(STALE_SOURCES)
        .bind(ROWS)
        .try_map(|row: PgRow| {
            Ok(StaleSource {
                id: row.try_get("id")?,
                project: row.try_get("project_id")?,
                edited_at_ms: row.try_get("updated_at_ms")?,
            })
        })
        .fetch_all(&mut *db)
        .await?;
    let nodes: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM nodes WHERE revoked_at IS NULL ORDER BY id LIMIT $1")
            .bind(ROWS)
            .fetch_all(&mut *db)
            .await?;
    let mut worker_slots = Vec::new();
    for node in nodes {
        let view = aq_machine_control::slots::view_at(db, node, now.max(0) as u64)
            .await
            .map_err(|_| Error::Unknown)?;
        worker_slots.push((node, view.observation_key(), view.observation_detail()));
    }
    use aq_stall_ladder::followthrough::{Ledger, Status, holds};
    let mut escalated = Vec::new();
    if let Some((bytes, paused)) = sqlx::query_as::<_, (Vec<u8>, Vec<Uuid>)>(
        "SELECT convert_to(ledger::text,'UTF8'), ARRAY(SELECT task_id FROM question_decisions
         WHERE state='pending' AND attempt_id IS NOT NULL
         UNION SELECT task_id FROM human_decision_requests JOIN review_subjects USING(subject_digest)
         WHERE state='pending') FROM supervisor_followthrough WHERE singleton"
    ).fetch_optional(&mut *db).await?
        && let Ok(ledger) = Ledger::from_bytes(&bytes).inspect_err(|e| tracing::warn!(%e, "hold reviews unavailable for digest"))
    {
        for f in ledger.findings.values() {
            let c = &f.cause;
            if holds::reviewing(f) && f.status == Status::Escalated
                && reached(now, bound(f.opened_at_ms), limits.digest_stale_finding_ms)
                && !reached(now, bound(f.next_check_ms), limits.digest_stale_finding_ms)
                && !paused.contains(&c.task) && crate::hold_notice::actionable(&c.state)
            {
                // Replace generic advice with the exact read. Keep excerpts local.
                let report = holds.iter().find(|h| h.project == c.project && h.task == c.task)
                    .and_then(|h| h.report.as_ref()).filter(|r| r.subject == c.subject);
                let action = report.map_or(f.next_action.as_str(), |r| r.read.as_str());
                let mut item = finding(Signal::Hold, clean(&c.state), Some(c.project), f.id.to_string(),
                    (1, bound(c.since_ms)), format!("project {}, task {}, review {}, {} affected. {}",
                    c.project, c.task, f.id, f.affected.len(), action.trim_end_matches('.')));
                item.pinned_result_read = report.is_some();
                escalated.push(item);
            }
        }
    }
    let running_since_ms =
        now.saturating_sub(bound(worker_scope.offline_after_secs.saturating_mul(1000)));
    let health = health::gather(db, now, limits, running_since_ms).await?;
    tx.commit().await?;
    Ok(Sources {
        health,
        escalated,
        worker_slots,
        default_branch_checks,
        active,
        telemetry_degraded: false,
        observation_quota,
        quota_refused_nodes: BTreeSet::new(),
        failures,
        running,
        holds,
        unstarted,
        capacity,
        #[cfg(feature = "project_environments")]
        environments,
        waiting,
        dependency_waits: Vec::new(),
        context_truncated,
        completions,
        supervisors,
        retries,
        credentials,
        stale_sources,
    })
}

#[cfg(feature = "project_environments")]
async fn environment_observations(
    db: &mut sqlx::PgConnection,
    worker_scope: WorkerScope<'_>,
    now: i64,
) -> Result<Vec<environment_capacity::Observation>> {
    use aq_project_policy::ProjectBinding;
    use sqlx::types::Json;

    type Wait = (Uuid, Uuid, String, i64, Json<ProjectBinding>, Vec<String>);
    let rows: Vec<Wait> = sqlx::query_as(
        "SELECT r.project_id,r.task_id,r.refusal->>'environment',r.recorded_at_ms,p.binding,
                ARRAY(SELECT service FROM task_workspace_services
                      WHERE home_project_id=r.project_id AND task_id=r.task_id
                      UNION SELECT jsonb_array_elements_text(r.refusal->'additional_needs')
                      ORDER BY service)
         FROM task_offer_refusals r JOIN project_execution_bindings p USING (project_id)
         WHERE r.refusal->>'code'='no_node_has_environment'
           AND p.binding->'enabled' = 'true'::jsonb
           AND p.binding->'allowed_environments' ? (r.refusal->>'environment')
           AND NOT EXISTS(SELECT 1 FROM execution_attempts a WHERE a.task_id=r.task_id AND a.holds_task)
         ORDER BY r.recorded_at_ms,r.task_id LIMIT $1",
    )
    .bind(ROWS)
    .fetch_all(&mut *db)
    .await?;
    let mut capacities = BTreeMap::new();
    let mut observations = Vec::with_capacity(rows.len());
    for (project, task, environment, since_ms, Json(binding), services) in rows {
        let key = (project, environment.clone(), services.clone());
        let capacity = match capacities.entry(key) {
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) => entry.insert(
                environment_capacity::read(
                    db,
                    &binding,
                    worker_scope,
                    &environment,
                    &services,
                    now,
                )
                .await?,
            ),
        };
        observations.push(environment_capacity::Observation {
            project,
            task,
            environment,
            since_ms,
            capacity: capacity.clone(),
        });
    }
    Ok(observations)
}

/// What one tick did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Tick {
    /// Digests composed and recorded.
    pub composed: usize,
    /// Of those, the ones delivered to an inbox.
    pub delivered: usize,
}

/// Compose the digest of each enabled supervisor that is due at `now`, and
/// `send` the ones to deliver to the supervisor's inbox (`send` names the
/// conversation). The message and the digest's record commit together; a
/// failed send records nothing, so the next tick composes it again.
pub async fn tick<E: Debug>(
    pool: &PgPool,
    now: i64,
    worker_scope: WorkerScope<'_>,
    telemetry_degraded: bool,
    quota_refused_nodes: BTreeSet<Uuid>,
    dependency_waits: impl AsyncFnOnce(u64) -> Vec<DependencyWait>,
    send: impl AsyncFn(&mut Transaction<'_, Postgres>, Uuid, &str, u64) -> std::result::Result<Uuid, E>,
) -> Result<Tick> {
    let (limits, _) = aq_role_settings::supervisor_limits(pool)
        .await
        .map_err(|_| Error::Unknown)?;
    let interval = bound(limits.digest_interval_ms);
    let mut done = Tick::default();
    if interval == 0 || now <= 0 {
        return Ok(done);
    }
    let due: Vec<(Uuid, Option<Uuid>)> = sqlx::query_as(DUE)
        .bind(now.saturating_sub(interval))
        .fetch_all(pool)
        .await?;
    if !due.is_empty() {
        let (delivery, _) = aq_role_settings::delivery_limits(pool)
            .await
            .map_err(|_| Error::Unknown)?;
        let settings = Settings {
            limits: limits.clone(),
            longest_merge_queue_wait_ms: delivery.longest_merge_queue_wait_ms,
        };
        let mut sources = gather(pool, now, &limits, worker_scope).await?;
        sources.telemetry_degraded = telemetry_degraded;
        sources.quota_refused_nodes = quota_refused_nodes;
        if sources
            .capacity
            .last()
            .is_some_and(|s| s.free_slots > 0 && now.saturating_sub(s.minute_ms) < 2 * MINUTE_MS)
        {
            sources.dependency_waits = dependency_waits(limits.digest_dependency_wait_ms).await;
        }
        for (conversation, project) in due {
            let scope = project.map_or(Scope::Global, Scope::Project);
            if let Some(delivered) =
                compose_one(pool, (conversation, scope), now, &settings, &sources, &send).await?
            {
                done.composed += 1;
                done.delivered += usize::from(delivered);
            }
        }
    }
    sqlx::query(RETAIN)
        .bind(bound(limits.mail_retained_messages))
        .execute(pool)
        .await?;
    Ok(done)
}

/// Compose and record one supervisor's digest: whether it was delivered, or
/// `None` when it was not composed (not due, composed elsewhere, or not sent).
async fn compose_one<E: Debug>(
    pool: &PgPool,
    (conversation, scope): (Uuid, Scope),
    now: i64,
    settings: &Settings,
    sources: &Sources,
    send: &impl AsyncFn(&mut Transaction<'_, Postgres>, Uuid, &str, u64) -> std::result::Result<Uuid, E>,
) -> Result<Option<bool>> {
    let findings = compose(scope, now, settings, sources);
    let digest = finding_set(&findings)?;
    let mut tx = crate::bridge_tx(pool).await?;
    // One composer per supervisor at a time; another server's tick skips it.
    let free: bool = sqlx::query_scalar(
        "SELECT pg_try_advisory_xact_lock(hashtextextended('aq.supervisor-digest/'||$1::text,0))",
    )
    .bind(conversation)
    .fetch_one(&mut *tx)
    .await?;
    if !free {
        return Ok(None);
    }
    let global = scope == Scope::Global;
    // Compositions track changes even after retention. Only an acknowledged
    // Global delivery can be due for a reminder. Never pile up unread copies.
    let (last, previous_digest, sent_at): (Option<i64>, Option<String>, Option<i64>) =
        sqlx::query_as(
            "SELECT d.composed_at_ms, d.findings_digest,
              (SELECT CASE WHEN r.message_id IS NOT NULL THEN m.created_at_ms END
               FROM supervisor_conversation_ids i JOIN mailbox_messages m ON m.thread_id=i.inbox_id
               LEFT JOIN supervisor_inbox_receipts r USING(message_id)
               WHERE $2 AND i.conversation_id=$1 AND m.sender='{\"kind\":\"system\",\"component\":\"digest\"}'::jsonb
               ORDER BY m.created_at_ms DESC, m.cursor DESC LIMIT 1)
             FROM supervisor_digests d WHERE d.conversation_id=$1 ORDER BY d.composed_at_ms DESC LIMIT 1",
        )
        .bind(conversation)
        .bind(global)
        .fetch_optional(&mut *tx)
        .await?.unwrap_or_default();
    if last.is_some_and(|last| now.saturating_sub(last) < bound(settings.limits.digest_interval_ms))
    {
        return Ok(None);
    }
    let mut message = None;
    let changed = should_deliver(&findings, &digest, previous_digest.as_deref());
    let follow_up = global
        && !changed
        && sent_at.is_some_and(|sent| reached(now, sent, settings.limits.digest_stale_finding_ms))
        && findings
            .iter()
            .any(|f| matches!(f.signal, Signal::Hold | Signal::NeverStarted));
    if changed || follow_up {
        let body = render(scope, now, &findings);
        let mut mail = tx.begin().await?;
        match send(&mut mail, conversation, &body, now as u64).await {
            Ok(id) => {
                mail.commit().await?;
                message = Some(id);
            }
            Err(error) => {
                mail.rollback().await?;
                tracing::warn!(%conversation, ?error, "supervisor digest delivery deferred");
                return Ok(None);
            }
        }
    }
    let findings = serde_json::to_value(&findings).map_err(|_| Error::Invalid)?;
    sqlx::query("INSERT INTO supervisor_digests(conversation_id,composed_at_ms,findings_digest,message_id,findings) VALUES($1,$2,$3,$4,$5) ON CONFLICT DO NOTHING")
        .bind(conversation)
        .bind(now)
        .bind(&digest)
        .bind(message)
        .bind(findings)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Some(message.is_some()))
}
