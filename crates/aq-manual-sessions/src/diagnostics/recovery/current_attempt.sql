-- A receiver failure belongs to the historical job. It cannot say whether the
-- exact attempt has since reconciled through an ordinary Git push or replay.
-- `custody_blocker` names the first missing central evidence while it has not.
SELECT jsonb_build_object(
<<<<<<< HEAD
    'attempt_id', attempt_id, 'holds_task', holds_task,
    'compute_released', released, 'report_id', report_id,
    'stop', stop, 'source', source, 'effects', effects, 'git_head', head,
    'receipts_reconciled', reconciled,
    'custody_blocker', CASE
        WHEN reconciled THEN NULL
        WHEN released IS NOT TRUE THEN 'compute_not_released'
        WHEN report_id IS NULL THEN 'result_missing'
        WHEN stop IS DISTINCT FROM 'stopped' OR stop_digest IS NULL THEN 'stop_unproven'
        WHEN (source IS DISTINCT FROM 'retained' OR source_digest IS NULL) AND head IS NULL
            THEN 'source_not_pushed'
        WHEN source IS DISTINCT FROM 'retained' OR source_digest IS NULL
            THEN 'source_unrecorded'
        WHEN effects IS DISTINCT FROM 'quiescent' OR effects_digest IS NULL
            THEN 'effects_unreconciled'
        ELSE 'attempt_unfinished' END)
FROM (
    SELECT a.attempt_id, a.holds_task, c.released, r.report_id, p.head,
        h.state#>>'{stop,kind}' AS stop, h.state#>>'{retention,kind}' AS source,
        h.state#>>'{effects,kind}' AS effects,
        h.state#>>'{stop,receipt,digest}' AS stop_digest,
        h.state#>>'{retention,receipt,digest}' AS source_digest,
        h.state#>>'{effects,receipt,digest}' AS effects_digest,
        COALESCE(
            c.released AND r.report_id IS NOT NULL
            AND h.state->>'status' = 'finished'
            AND h.state#>>'{stop,kind}' = 'stopped'
            AND h.state#>>'{retention,kind}' = 'retained'
            AND h.state#>>'{effects,kind}' = 'quiescent'
            AND h.state#>>'{stop,receipt,digest}' IS NOT NULL
            AND h.state#>>'{retention,receipt,digest}' IS NOT NULL
            AND h.state#>>'{effects,receipt,digest}' IS NOT NULL, false) AS reconciled
    FROM worker_receipt_recoveries w
    JOIN execution_attempts a ON a.attempt_id = (w.target->>'expected_attempt_id')::uuid
    JOIN profiled_launches l ON l.attempt_id = a.attempt_id
    JOIN execution_attempt_slots s ON s.attempt_id = a.attempt_id
    LEFT JOIN execution_attempt_compute c ON c.attempt_id = a.attempt_id
    LEFT JOIN profiled_authority_hot h ON h.attempt_id = a.attempt_id
    LEFT JOIN profiled_result_heads r ON r.attempt_id = a.attempt_id
    LEFT JOIN delivery_pushed_results p ON p.report_id = r.report_id AND p.attempt_id = a.attempt_id
    WHERE w.operation_id = $1 AND w.project_id = $2
      AND l.execution_spec#>>'{lifecycle,project_id}' = w.project_id::text
      AND s.node_id = w.node_id AND s.slot = (w.target->>'slot')::integer
      AND l.launch_binding#>>'{session,node_id}' = w.node_id::text
      AND l.launch_binding#>>'{session,boot_id}' = w.target->>'boot_id'
      AND l.launch_binding->>'assignment_generation' = w.target->>'expected_generation'
) current
=======
    'attempt_id', a.attempt_id, 'holds_task', a.holds_task,
    'compute_released', c.released, 'report_id', r.report_id,
    'stop', h.state#>>'{stop,kind}', 'source', h.state#>>'{retention,kind}',
    'effects', h.state#>>'{effects,kind}', 'git_head', p.head,
    -- Another claim now uses the original slot. Recovery still addresses this
    -- stopped attempt by its own identity and never touches that occupant.
    'slot_reassigned', EXISTS (
        SELECT 1 FROM execution_attempt_slots other
        JOIN execution_attempts active USING (attempt_id, node_id)
        LEFT JOIN execution_attempt_compute oc USING (attempt_id)
        WHERE other.node_id = s.node_id AND other.slot = s.slot
          AND other.attempt_id <> s.attempt_id
          AND active.holds_task AND oc.released IS DISTINCT FROM TRUE
    ) OR EXISTS (
        SELECT 1 FROM manual_agent_slots other
        JOIN manual_agent_sessions m ON m.id = other.session_id
        WHERE other.node_id = s.node_id AND other.slot = s.slot
          AND m.stopped_at_ms IS NULL
    ),
    'receipts_reconciled', COALESCE(
        c.released AND r.report_id IS NOT NULL
        AND h.state->>'status' = 'finished'
        AND h.state#>>'{stop,kind}' = 'stopped'
        AND h.state#>>'{retention,kind}' = 'retained'
        AND h.state#>>'{effects,kind}' = 'quiescent'
        AND h.state#>>'{stop,receipt,digest}' IS NOT NULL
        AND h.state#>>'{retention,receipt,digest}' IS NOT NULL
        AND h.state#>>'{effects,receipt,digest}' IS NOT NULL, false))
FROM worker_receipt_recoveries w
JOIN execution_attempts a ON a.attempt_id = (w.target->>'expected_attempt_id')::uuid
JOIN profiled_launches l ON l.attempt_id = a.attempt_id
JOIN execution_attempt_slots s ON s.attempt_id = a.attempt_id
LEFT JOIN execution_attempt_compute c ON c.attempt_id = a.attempt_id
LEFT JOIN profiled_authority_hot h ON h.attempt_id = a.attempt_id
LEFT JOIN profiled_result_heads r ON r.attempt_id = a.attempt_id
LEFT JOIN delivery_pushed_results p ON p.report_id = r.report_id AND p.attempt_id = a.attempt_id
WHERE w.operation_id = $1 AND w.project_id = $2
  AND l.execution_spec#>>'{lifecycle,project_id}' = w.project_id::text
  AND s.node_id = w.node_id AND s.slot = (w.target->>'slot')::integer
  AND l.launch_binding#>>'{session,node_id}' = w.node_id::text
  AND l.launch_binding#>>'{session,boot_id}' = w.target->>'boot_id'
  AND l.launch_binding->>'assignment_generation' = w.target->>'expected_generation'
>>>>>>> refs/remotes/central/main
