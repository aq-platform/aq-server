SELECT a.holds_task,
    b.revision = r.project_revision AS binding_current,
    EXISTS (
        SELECT FROM task_holds_current t
        WHERE t.project_id = r.project_id AND t.task_id = a.task_id
          AND t.attempt_id = a.attempt_id AND t.reason = r.blocker
    ) AS current_hold,
    (convert_from(report.receipt_bytes,'UTF8')::jsonb->>'recorded_at_ms')::bigint AS report_recorded_at_ms,
    COALESCE(hot.state->>'cancellation_id' IS NOT NULL OR
        convert_from(report.report_bytes,'UTF8')::jsonb @>
            '{"outcome":"failed","stop":{"reason":"guardian_failure"}}'::jsonb, false) AS source_interrupted,
    h.report_id, p.report_revision, hot.record_revision AS authority_revision,
    hot.state#>>'{stop,receipt,digest}' AS stop_receipt,
    hot.state#>>'{retention,receipt,digest}' AS source_receipt,
    hot.state#>>'{effects,receipt,digest}' AS effects_receipt,
    EXISTS (
        SELECT FROM stopped_attempt_settlements s
        WHERE s.attempt_id = a.attempt_id AND s.source_disposition = 'source_not_found'
    ) AS source_not_found,
    EXISTS (
        SELECT FROM playbook_host_operations o
        WHERE o.subject_id = a.task_id::text AND o.status = 'running'
          AND o.request#>>'{result_ready,result_id}' = h.report_id::text
        UNION ALL
        SELECT FROM playbook_effects e
        WHERE e.receipt->>'result_id' = h.report_id::text AND e.status = 'pending'
    ) AS delivery_pending
FROM task_attempt_recovery r
JOIN execution_attempts a USING (attempt_id)
JOIN project_execution_bindings b USING (project_id)
LEFT JOIN profiled_authority_hot hot USING (attempt_id)
LEFT JOIN profiled_result_heads h USING (attempt_id)
LEFT JOIN profiled_result_reports report USING (attempt_id, report_id)
LEFT JOIN result_revision_pins p USING (report_id)
WHERE (r.attempt_id, r.project_revision) = ($1, $2)
