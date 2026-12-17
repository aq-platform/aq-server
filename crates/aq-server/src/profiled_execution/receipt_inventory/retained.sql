-- Read one enrolled node's immutable launch and receipts in a single snapshot.
-- The result head, recorded delivery facts, and compute release are distinct evidence.
SELECT n.machine_key, s.slot, l.launch_binding,
       started.phase_envelope_bytes AS started_request,
       started.phase_ack_bytes AS started_receipt,
       stopped.phase_envelope_bytes AS stopped_request,
       stopped.phase_ack_bytes AS stopped_receipt,
       report.report_id, report.report_bytes,
       pushed.task_ref, pushed.head AS pushed_head,
       g.task_ref AS prepared_ref, COALESCE(g.lease,g.base) AS prepared_head,
       compute.released AS compute_released,
       facts.report_id IS NOT NULL AS delivery_facts_recorded,
       EXISTS (
           SELECT 1 FROM execution_attempt_slots other
           JOIN execution_attempts active USING (attempt_id, node_id)
           LEFT JOIN execution_attempt_compute c USING (attempt_id)
           WHERE other.node_id = s.node_id AND other.slot = s.slot
             AND other.attempt_id <> s.attempt_id
             AND active.holds_task AND c.released IS DISTINCT FROM TRUE
       ) OR EXISTS (
           SELECT 1 FROM manual_agent_slots other
           JOIN manual_agent_sessions m ON m.id = other.session_id
           WHERE other.node_id = s.node_id AND other.slot = s.slot
             AND m.stopped_at_ms IS NULL
       ) AS slot_reassigned
FROM execution_attempts a
JOIN nodes n ON n.id = a.node_id
JOIN execution_attempt_slots s USING (attempt_id, node_id)
JOIN profiled_launches l USING (attempt_id)
LEFT JOIN profiled_started_receipts started ON started.attempt_id = a.attempt_id AND started.node_id = a.node_id
LEFT JOIN profiled_stopped_receipts stopped ON stopped.attempt_id = a.attempt_id AND stopped.node_id = a.node_id
LEFT JOIN execution_attempt_compute compute ON compute.attempt_id = a.attempt_id
LEFT JOIN profiled_result_heads h ON h.attempt_id = a.attempt_id
LEFT JOIN profiled_result_reports report ON report.report_id = h.report_id AND report.attempt_id = a.attempt_id AND report.node_id = a.node_id
LEFT JOIN delivery_pushed_results pushed ON pushed.report_id = report.report_id AND pushed.attempt_id = a.attempt_id
LEFT JOIN delivery_git_grants g ON g.attempt_id=a.attempt_id AND pushed.report_id IS NULL
LEFT JOIN delivery_result_facts facts ON facts.report_id = report.report_id AND facts.attempt_id = a.attempt_id
WHERE a.node_id = $1 AND a.attempt_id = $2
