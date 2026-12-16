-- Only current claims and current gates. Old delivery decisions survive
-- release, so selecting all historical "held" decisions resurrects old work.
WITH gates AS (
    SELECT project_id, task_id, comment_id AS identity, reason,
           (extract(epoch FROM held_at)*1000)::bigint AS since_ms,
           attempt_id, NULL::uuid AS report_id, 0 AS priority
    FROM task_holds_current
    UNION ALL
    SELECT (l.execution_spec#>>'{lifecycle,project_id}')::uuid, a.task_id,
           COALESCE(r.report_id,a.attempt_id), COALESCE(d.reason,'stopped_claim'),
           COALESCE((convert_from(s.receipt_bytes,'UTF8')::jsonb->>'recorded_at_ms')::bigint,d.decided_at_ms),
           a.attempt_id,r.report_id,1
    FROM execution_attempts a
    JOIN profiled_launches l USING(attempt_id)
    JOIN profiled_stopped_receipts s USING(attempt_id)
    LEFT JOIN profiled_result_heads r USING(attempt_id)
    LEFT JOIN delivery_decisions d ON d.result_id=r.report_id
    WHERE a.holds_task AND (d.decision IS NULL OR d.decision='held')
    UNION ALL
    SELECT f.project_id,f.task_id,f.task_id,f.refusal->>'code',f.recorded_at_ms,NULL,NULL,2
    FROM task_offer_refusals f
    WHERE NOT EXISTS(SELECT FROM execution_attempts a WHERE a.task_id=f.task_id AND a.holds_task)
)
SELECT DISTINCT ON (g.task_id) g.*, b.revision
FROM gates g JOIN project_execution_bindings b USING(project_id)
WHERE b.deleted IS NULL AND b.binding->>'enabled'='true' AND g.reason IS NOT NULL AND g.since_ms <= $1
ORDER BY g.task_id,g.priority,g.since_ms,g.identity
