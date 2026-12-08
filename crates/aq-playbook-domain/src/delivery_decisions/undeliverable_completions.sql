-- Read-only audit (docs/operations/undeliverable-completions.md): every task
-- that an automatic or playbook settlement completed from a result whose
-- process outcome was not success, or that had no source receipt (no
-- source_receipt_ids and no confirmed push of its task ref). It reopens nothing.
SELECT a.task_id,
       s.attempt_id,
       s.report_id,
       report.body->>'outcome' AS process_outcome,
       COALESCE(jsonb_array_length(report.body->'source_receipt_ids'), 0)::INT AS source_receipts,
       p.head AS pushed_head,
       s.evidence->>'decided_by' AS decided_by,
       d.decision AS delivery_decision,
       s.updated_at_ms AS completed_at_ms
FROM profiled_auto_settlements s
JOIN execution_attempts a ON a.attempt_id = s.attempt_id
JOIN profiled_result_reports r ON r.report_id = s.report_id
CROSS JOIN LATERAL (SELECT convert_from(r.report_bytes, 'UTF8')::jsonb AS body) report
LEFT JOIN delivery_pushed_results p ON p.report_id = s.report_id AND p.head IS NOT NULL
LEFT JOIN delivery_decisions d ON d.result_id = s.report_id
WHERE s.disposition = 'confirmed'
  AND (report.body->>'outcome' IS DISTINCT FROM 'success'
       OR (COALESCE(jsonb_array_length(report.body->'source_receipt_ids'), 0) = 0
           AND p.report_id IS NULL))
ORDER BY s.updated_at_ms DESC, s.report_id;
