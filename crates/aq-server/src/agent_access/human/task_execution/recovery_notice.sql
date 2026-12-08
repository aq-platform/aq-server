SELECT i.task_id, i.project_id, i.predecessor, i.operation_id
FROM owner_task_retry_intents i
JOIN dashboard_operations o USING (operation_id)
JOIN execution_attempts e ON e.attempt_id = i.predecessor AND e.task_id = i.task_id
WHERE e.holds_task AND i.released_at IS NULL
  AND o.disposition = 'rejected' AND o.response->>'reason' = 'owner_retry_evidence_wait_expired'
  AND NOT EXISTS (
    SELECT FROM owner_task_retry_intents newer JOIN dashboard_operations n USING (operation_id)
    WHERE newer.task_id = i.task_id AND (n.created_at, n.operation_id) > (o.created_at, o.operation_id)
  )
  AND NOT EXISTS (
    SELECT FROM mailbox_operations m WHERE m.operation_id = i.operation_id
      AND m.response->>'contract' = 'internal-work-supervisor-notice-1'
  )
ORDER BY o.created_at, i.operation_id
LIMIT 1 FOR UPDATE OF i, e SKIP LOCKED
