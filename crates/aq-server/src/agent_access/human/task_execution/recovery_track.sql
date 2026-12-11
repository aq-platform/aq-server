WITH predecessors AS (
    SELECT DISTINCT ON (a.task_id) a.task_id, a.attempt_id, a.holds_task, h.state
    FROM execution_attempts a
    LEFT JOIN profiled_authority_hot h USING (attempt_id)
    LEFT JOIN profiled_launches l USING (attempt_id)
    WHERE a.task_id = ANY($2) AND a.kind = 'profiled_v1'
      AND l.launch_manifest#>>'{bindings,project_id}' = $1::uuid::text
    ORDER BY a.task_id, a.holds_task DESC,
      (l.graph_task_observation#>>'{native_offer,offered,clock,server_time_ms}')::bigint DESC NULLS LAST,
      a.attempt_id DESC
)
INSERT INTO task_attempt_recovery
    (project_id, project_revision, task_id, attempt_id, blocker, owner, action, next_check_at_ms)
SELECT b.project_id, b.revision, p.task_id, p.attempt_id, $4, $5, $6, $7
FROM predecessors p JOIN project_execution_bindings b ON b.project_id = $1 AND b.revision = $3
WHERE ($8 OR (p.holds_task AND (
    p.state->>'status' IN ('finished', 'declined')
    OR (p.state->>'execution_deadline_ms')::bigint <= $7
))) AND NOT EXISTS (
    SELECT FROM task_attempt_recovery r
    WHERE (r.attempt_id, r.project_revision) = (p.attempt_id, b.revision)
      AND r.next_check_at_ms IS NOT NULL
)
ON CONFLICT (attempt_id, project_revision) DO UPDATE
SET blocker = excluded.blocker, owner = excluded.owner, action = excluded.action,
    next_check_at_ms = excluded.next_check_at_ms, last_checked_at_ms = NULL, evidence_checked = NULL
WHERE task_attempt_recovery.next_check_at_ms IS NULL
