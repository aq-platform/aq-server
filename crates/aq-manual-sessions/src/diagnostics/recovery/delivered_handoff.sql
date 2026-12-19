-- Current results whose stopped facts an accepted receipt recovery left unrecorded.
-- `save` kept the success only when its delivered handoff named the current report
-- with recorded delivery facts, the node's stop and released compute. The trigger
-- carries no proof: the settlement owner re-reads source and effects under its locks.
SELECT h.report_id
FROM profiled_result_heads h
JOIN execution_attempts a USING (attempt_id)
JOIN execution_attempt_compute c USING (attempt_id)
JOIN profiled_authority_hot hot USING (attempt_id)
WHERE a.holds_task AND c.released
  AND hot.state#>>'{stop,kind}' = 'stopped'
  AND (hot.state#>>'{retention,kind}' IS DISTINCT FROM 'retained'
    OR hot.state#>>'{effects,kind}' IS DISTINCT FROM 'quiescent')
  AND ($1::uuid IS NULL OR h.report_id > $1)
  AND ($3::uuid IS NULL OR h.report_id = $3)
  AND EXISTS (
    SELECT FROM worker_receipt_recoveries w
    JOIN execution_attempt_slots s ON s.attempt_id = h.attempt_id AND s.node_id = w.node_id
    JOIN profiled_launches l ON l.attempt_id = s.attempt_id
    WHERE w.target->>'expected_attempt_id' = h.attempt_id::text
      AND w.target->>'node_id' = w.node_id::text
      AND w.target->>'slot' = s.slot::text
      AND l.execution_spec#>>'{lifecycle,project_id}' = w.project_id::text
      AND l.launch_binding#>>'{session,node_id}' = w.node_id::text
      AND l.launch_binding#>>'{session,boot_id}' = w.target->>'boot_id'
      AND l.launch_binding->>'assignment_generation' = w.target->>'expected_generation'
      AND w.result->>'ok' = 'true'
      AND w.result#>>'{details,handoff,state}' = 'delivered'
      AND w.result#>>'{details,handoff,report_id}' = h.report_id::text)
ORDER BY h.report_id
LIMIT $2
