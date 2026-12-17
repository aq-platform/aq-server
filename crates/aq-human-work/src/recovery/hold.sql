-- Match the live gates in stall/followthrough/holds.sql. A task hold can
-- explicitly pin a released attempt. Otherwise use only a current stopped claim.
WITH gates AS (
    -- Only Work's current admission read can name a released report here.
    SELECT report_id AS identity, 'replacement_result_retry_required' AS reason, attempt_id, -1 AS priority
    FROM profiled_result_heads WHERE report_id=$3
    UNION ALL
    SELECT h.comment_id,h.reason,h.attempt_id,0
    FROM task_holds_current h WHERE (h.project_id,h.task_id)=($1,$2)
    UNION ALL
    SELECT NULL,NULL,a.attempt_id,1
    FROM execution_attempts a WHERE a.task_id=$2 AND a.holds_task
    UNION ALL
    SELECT f.task_id,f.refusal->>'code',NULL,2
    FROM task_offer_refusals f WHERE (f.project_id,f.task_id)=($1,$2)
      AND NOT EXISTS (SELECT 1 FROM execution_attempts a WHERE a.task_id=$2 AND a.holds_task)
)
SELECT COALESCE(g.identity,head.report_id,g.attempt_id),
       CASE WHEN m.observed_at_ms IS NOT NULL AND s.reason='graph_version_conflict'
            THEN 'merged_graph_version_conflict'
            WHEN m.observed_at_ms IS NOT NULL AND COALESCE(g.reason,d.reason)='policy'
            THEN 'merged_policy_review'
            ELSE COALESCE(g.reason,d.reason,'stopped_claim') END,
       greatest((convert_from(stop.receipt_bytes,'UTF8')::jsonb->>'recorded_at_ms')::bigint,
                (convert_from(rep.receipt_bytes,'UTF8')::jsonb->>'recorded_at_ms')::bigint,
                m.observed_at_ms)
FROM gates g
JOIN project_execution_bindings b ON b.project_id=$1 AND b.deleted IS NULL AND b.binding->>'enabled'='true'
LEFT JOIN execution_attempts a ON (a.attempt_id,a.task_id)=(g.attempt_id,$2)
LEFT JOIN profiled_launches l ON l.attempt_id=a.attempt_id AND l.execution_spec#>>'{lifecycle,project_id}'=b.project_id::text
LEFT JOIN profiled_stopped_receipts stop ON stop.attempt_id=l.attempt_id
LEFT JOIN profiled_result_heads head ON head.attempt_id=l.attempt_id
LEFT JOIN profiled_result_reports rep ON (rep.attempt_id,rep.report_id)=(l.attempt_id,head.report_id)
LEFT JOIN delivery_decisions d ON (d.result_id,d.task_id)=(head.report_id,$2)
LEFT JOIN profiled_auto_settlements s ON (s.report_id,s.attempt_id,s.task_id)=(head.report_id,l.attempt_id,$2)
  AND s.disposition='held'
LEFT JOIN LATERAL (
    SELECT max(observed_at_ms) AS observed_at_ms FROM delivery_merge_evidence e
    WHERE a.holds_task AND (e.project_id,e.task_id,e.attempt_id,e.result_id)=(b.project_id,$2,l.attempt_id,head.report_id)
) m ON true
WHERE g.priority<>1 OR (stop.attempt_id IS NOT NULL AND (d.decision IS NULL OR d.decision='held'))
ORDER BY g.priority LIMIT 1
