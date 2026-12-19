-- A completed receiver request is useful only for the original assignment.
-- Never copy free-form worker output, reason text or an earlier boot's response.
SELECT CASE
    WHEN w.unavailable_reason='recovery_expired' THEN 'request_expired'
    WHEN w.unavailable_reason IS NOT NULL THEN 'receiver_unavailable'
    WHEN w.result->>'ok'='false' AND w.result#>>'{details,refusal}'='digest_mismatch'
        THEN 'digest_mismatch'
    WHEN w.result->>'ok'='false' THEN 'receipt_refused'
    WHEN w.result->>'ok'='true' THEN 'receipt_still_missing'
    WHEN w.expires_at_ms <= $3 THEN 'request_expired'
    ELSE 'awaiting_receiver'
END, w.operation_id
FROM worker_receipt_recoveries w
JOIN execution_attempt_slots s ON s.attempt_id=$1 AND s.node_id=w.node_id
JOIN profiled_launches l ON l.attempt_id=s.attempt_id
WHERE w.project_id=$2 AND w.target->>'expected_attempt_id'=$1::uuid::text
  AND l.execution_spec#>>'{lifecycle,project_id}'=w.project_id::text
  AND w.target->>'node_id'=w.node_id::text
  AND w.target->>'slot'=s.slot::text
  AND l.launch_binding#>>'{session,node_id}'=w.node_id::text
  AND l.launch_binding#>>'{session,boot_id}'=w.target->>'boot_id'
  AND l.launch_binding->>'assignment_generation'=w.target->>'expected_generation'
ORDER BY w.requested_at_ms DESC,w.operation_id DESC LIMIT 1
