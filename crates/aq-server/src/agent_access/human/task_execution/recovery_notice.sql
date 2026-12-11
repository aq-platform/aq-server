SELECT i.task_id, i.project_id, i.project_revision, i.predecessor, i.operation_id,
       COALESCE(i.wait_reason, 'owner_retry_evidence_wait_expired') AS blocker
FROM owner_task_retry_intents i
JOIN dashboard_operations o USING (operation_id)
JOIN project_execution_bindings b ON (b.project_id, b.revision) = (i.project_id, i.project_revision)
JOIN execution_attempts e ON e.attempt_id = i.predecessor AND e.task_id = i.task_id
WHERE e.holds_task AND i.released_at IS NULL
  AND o.disposition = 'rejected' AND o.response->>'reason' = 'owner_retry_evidence_wait_expired'
  AND NOT EXISTS (
    SELECT FROM owner_task_retry_intents newer JOIN dashboard_operations n USING (operation_id)
    WHERE newer.task_id = i.task_id AND (n.created_at, n.operation_id) > (o.created_at, o.operation_id)
  )
  AND NOT EXISTS (
    SELECT FROM task_attempt_recovery r
    WHERE (r.attempt_id, r.project_revision) = (i.predecessor, i.project_revision)
      AND r.retry_operation_id = i.operation_id
  )
ORDER BY o.created_at, i.operation_id
LIMIT 1 FOR UPDATE OF i SKIP LOCKED
