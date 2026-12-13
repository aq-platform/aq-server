-- The offer re-observes current policy and verifies retention before linking.
-- Only unused exports, including this task's proven never-granted offers, can
-- be adopted. The launch link guard enforces the same consumer restriction.
SELECT e.operation_id
FROM profiled_source_exports e
CROSS JOIN LATERAL (SELECT convert_from(e.request_bytes,'UTF8')::jsonb AS request) q
WHERE e.project_id=$1 AND e.state='verified'
  AND ($7::uuid IS NULL OR e.operation_id=$7)
  AND q.request->>'project_revision'=$2 AND q.request->>'repository_id'=$3
  AND q.request->>'binding_generation'=$4 AND q.request#>>'{base,hex}'=$5
  AND ($8::text IS NULL OR q.request->>'source_retention_handle'=$8)
  AND NOT EXISTS (
    SELECT 1 FROM profiled_launch_source_exports x JOIN execution_attempts a USING (attempt_id)
    WHERE x.operation_id=e.operation_id
      AND NOT (a.task_id=$6 AND NOT a.holds_task AND profiled_never_granted_valid(a.attempt_id))
  )
-- Stable selection also works on historical stores without created_at_ms.
ORDER BY e.operation_id
LIMIT 1
