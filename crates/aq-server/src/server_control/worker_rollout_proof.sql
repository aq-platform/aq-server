SELECT a.attempt_id, s.operation_id, r.report_id,
       (convert_from(s.receipt_bytes, 'UTF8')::jsonb->>'recorded_at_ms')::bigint AS started_at_ms,
       (convert_from(r.receipt_bytes, 'UTF8')::jsonb->>'recorded_at_ms')::bigint AS recorded_at_ms
FROM execution_attempts a
JOIN nodes n ON n.id=a.node_id
JOIN profiled_started_receipts s USING (attempt_id)
JOIN profiled_result_heads h USING (attempt_id)
JOIN profiled_result_reports r ON r.report_id=h.report_id AND r.node_id=a.node_id
WHERE n.id=$1 AND n.revoked_at IS NULL
  AND right(n.worker_version, 41)='+' || $2
  AND a.worker_build->>'worker_commit'=$2
  AND s.node_id=a.node_id
  AND convert_from(r.report_bytes, 'UTF8')::jsonb->>'outcome'='success'
  AND (convert_from(s.receipt_bytes, 'UTF8')::jsonb->>'recorded_at_ms')::bigint >= $3
  AND (convert_from(r.receipt_bytes, 'UTF8')::jsonb->>'recorded_at_ms')::bigint <= $4
ORDER BY recorded_at_ms, a.attempt_id
LIMIT 1
