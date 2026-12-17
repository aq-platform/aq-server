-- Only current claims and current gates. Old delivery decisions survive
-- release, so selecting all historical "held" decisions resurrects old work.
-- Evaluate historical candidates once across all enabled projects.
WITH gates AS MATERIALIZED (
    SELECT project_id, task_id, comment_id AS identity, reason,
           (extract(epoch FROM held_at)*1000)::bigint AS since_ms,
           attempt_id, 0 AS priority
    FROM task_holds_current
    UNION ALL
    SELECT (l.execution_spec#>>'{lifecycle,project_id}')::uuid, a.task_id,
           COALESCE(r.report_id,a.attempt_id), COALESCE(d.reason,'stopped_claim'),
           COALESCE((convert_from(s.receipt_bytes,'UTF8')::jsonb->>'recorded_at_ms')::bigint,d.decided_at_ms),
           a.attempt_id,1
    FROM execution_attempts a
    JOIN profiled_launches l USING(attempt_id)
    JOIN profiled_stopped_receipts s USING(attempt_id)
    LEFT JOIN profiled_result_heads r USING(attempt_id)
    LEFT JOIN delivery_decisions d ON d.result_id=r.report_id
    WHERE a.holds_task AND (d.decision IS NULL OR d.decision='held')
    UNION ALL
    SELECT f.project_id,f.task_id,f.task_id,f.refusal->>'code',f.recorded_at_ms,NULL,
           CASE WHEN f.refusal->>'code'='node_opencode_route_unavailable' THEN 5 ELSE 2 END
    FROM task_offer_refusals f
    WHERE NOT EXISTS(SELECT FROM execution_attempts a WHERE a.task_id=f.task_id AND a.holds_task)
    UNION ALL
    -- Candidate only. A past failure never establishes a current gate.
    -- Prefer a live hold and never borrow a newer attempt's receipts.
    (SELECT DISTINCT ON (w.project_id,a.task_id) w.project_id,a.task_id,w.operation_id,
           'reconciled_receipts_draft_dependency',w.requested_at_ms,a.attempt_id,3
    FROM worker_receipt_recoveries w
    JOIN execution_attempts a ON a.attempt_id=(w.target->>'expected_attempt_id')::uuid
    JOIN profiled_result_heads rh USING (attempt_id)
    JOIN delivery_pushed_results p USING (attempt_id,report_id)
    WHERE w.unavailable_reason IS NOT NULL AND w.result IS NULL
      AND NOT EXISTS(SELECT FROM execution_attempts x WHERE x.task_id=a.task_id AND x.holds_task)
    ORDER BY w.project_id,a.task_id,w.requested_at_ms DESC,w.operation_id)
    UNION ALL
    -- A released result can still require consent. Exclude superseded runs,
    -- but never let an unstarted reservation hide its predecessor. The reader
    -- rechecks admission before reporting any of these historical candidates.
    SELECT (l.execution_spec#>>'{lifecycle,project_id}')::uuid, a.task_id,
           r.report_id, 'replacement_result_retry_required',
           coalesce(rel.recorded_at_ms,(expired.receipt->>'recorded_at_ms')::bigint), a.attempt_id, 4
    FROM execution_attempts a
    JOIN profiled_launches l USING(attempt_id)
    JOIN profiled_result_heads r USING(attempt_id)
    LEFT JOIN profiled_replacement_releases rel USING(attempt_id)
    LEFT JOIN profiled_stopped_dispositions expired ON expired.attempt_id=a.attempt_id
        AND expired.receipt->>'reason'='hold_expired'
    WHERE (rel.attempt_id IS NOT NULL OR expired.attempt_id IS NOT NULL)
      AND NOT EXISTS(SELECT FROM execution_attempts x WHERE x.task_id=a.task_id AND x.holds_task)
      AND NOT EXISTS(
        SELECT FROM execution_attempts x JOIN profiled_started_receipts started USING(attempt_id)
        WHERE x.task_id=a.task_id
          AND coalesce(x.state#>>'{offer,binding,assignment_generation}',x.state#>>'{offer,attempt,generation}')::bigint
            > coalesce(a.state#>>'{offer,binding,assignment_generation}',a.state#>>'{offer,attempt,generation}')::bigint)
)
-- The caller selects the first validated candidate per task in priority order.
SELECT g.project_id, g.task_id, g.identity, g.since_ms,
       g.attempt_id, r.report_id, b.revision,
       CASE WHEN m.operation_id IS NOT NULL AND s.reason='graph_version_conflict'
                 THEN 'merged_graph_version_conflict'
            WHEN m.operation_id IS NOT NULL AND g.reason='policy'
                 THEN 'merged_policy_review'
            ELSE g.reason END AS reason,
       concat_ws(', ', 'current hold ' || g.reason, 'delivery ' || d.reason,
            'verified PR #' || m.pull_request || ' merged as ' || m.merge_sha,
            'settlement ' || s.reason, 'expected task v' || s.expected_version,
            'operation ' || s.operation_id) AS evidence
FROM gates g JOIN project_execution_bindings b USING(project_id)
-- A task-level hold takes precedence, but must not hide a stopped result.
-- Never attach an earlier released attempt or another project's receipts.
LEFT JOIN execution_attempts a ON a.attempt_id=g.attempt_id AND a.task_id=g.task_id AND a.holds_task
LEFT JOIN profiled_launches l ON l.attempt_id=a.attempt_id AND l.execution_spec#>>'{lifecycle,project_id}'=g.project_id::text
LEFT JOIN profiled_result_heads r ON r.attempt_id=l.attempt_id
LEFT JOIN delivery_decisions d ON d.result_id=r.report_id AND d.task_id=g.task_id AND d.decision='held'
LEFT JOIN profiled_auto_settlements s ON s.report_id=r.report_id AND s.attempt_id=r.attempt_id
    AND s.task_id=g.task_id AND s.disposition='held'
LEFT JOIN LATERAL (
    SELECT e.operation_id,e.pull_request,e.merge_sha FROM delivery_merge_evidence e
    WHERE (e.project_id,e.task_id,e.attempt_id,e.result_id)=(g.project_id,g.task_id,r.attempt_id,r.report_id)
    ORDER BY e.observed_at_ms DESC,e.operation_id LIMIT 1
) m ON true
WHERE b.deleted IS NULL AND b.binding->>'enabled'='true' AND g.reason IS NOT NULL AND g.since_ms <= $1
ORDER BY g.task_id,g.priority,g.since_ms,g.identity
