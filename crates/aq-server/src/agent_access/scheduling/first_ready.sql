-- A ready page has at most 64 rows. Skip immutable evidence already stored
-- before looking up the historical binding, and resolve each new clock once.
WITH candidate AS MATERIALIZED (
    SELECT evidence.task_id, evidence.ready_at_ms, evidence.work_class
    FROM unnest($3::uuid[], $4::bigint[], $5::text[]) AS evidence(task_id, ready_at_ms, work_class)
    LEFT JOIN LATERAL (
        SELECT true AS recorded
        FROM performance_task_first_ready stored
        WHERE stored.project_id = $1 AND stored.task_id = evidence.task_id
        LIMIT 1
    ) existing ON true
    WHERE existing.recorded IS NULL
), eligible_clock AS MATERIALIZED (
    SELECT clock.ready_at_ms
    FROM (SELECT DISTINCT ready_at_ms FROM candidate) clock
    CROSS JOIN LATERAL (
        SELECT record->'binding'->>'graph_workspace_id' AS graph_workspace
        FROM project_execution_binding_history
        WHERE project_id = $1 AND created_at_ms <= clock.ready_at_ms
        ORDER BY created_at_ms DESC, revision DESC
        LIMIT 1
    ) intake_binding
    WHERE intake_binding.graph_workspace = $2
)
INSERT INTO performance_task_first_ready(project_id, task_id, ready_at_ms, work_class)
SELECT $1, candidate.task_id, candidate.ready_at_ms, candidate.work_class
FROM candidate JOIN eligible_clock USING (ready_at_ms)
ON CONFLICT (project_id, task_id) DO NOTHING
