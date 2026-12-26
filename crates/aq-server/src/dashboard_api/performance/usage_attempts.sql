-- Select the bounded attempt set before counting its unresolved observations.
-- Scanning attempts in report order lets the fleet view stop at its limit;
-- task views still include attempts without a start or canonical observation.
WITH candidates AS NOT MATERIALIZED (
    SELECT a.attempt_id,
           s.selection#>>'{choice,model}' AS intended_model,
           (l.launch_binding->>'assignment_generation')::bigint AS assignment_generation,
           EXISTS (
               SELECT 1 FROM observation_events e
               WHERE e.attempt_id=a.attempt_id AND e.recorded_at_ms BETWEEN $3 AND $4
                 AND (e.decision->>'kind' IN ('append','unresolved') OR e.record#>>'{body,kind,kind}'='gap')
                 AND e.decision#>>'{supersedes,event_id}' IS NULL
           ) OR EXISTS (
               SELECT 1 FROM profiled_started_receipts r
               WHERE r.attempt_id=a.attempt_id
                 AND performance_started_at(r.receipt_bytes) BETWEEN $3 AND $4
           ) AS expected
    FROM execution_attempts a
    LEFT JOIN profiled_launches l USING(attempt_id)
    LEFT JOIN admission_source_observations so ON so.observation_id=l.source_observation_id
    LEFT JOIN intelligence_attempt_selections s USING(attempt_id)
    WHERE ($1::uuid IS NULL OR so.project_id=$1)
      AND ($2::uuid IS NULL OR a.task_id=$2)
      AND coalesce(
          (l.graph_task_observation#>>'{native_offer,offered,clock,server_time_ms}')::bigint,
          (s.selection->>'selected_at_ms')::bigint,
          0
      )<=$4
), bounded AS MATERIALIZED (
    SELECT * FROM candidates
    WHERE $2::uuid IS NOT NULL OR expected
    ORDER BY CASE WHEN $2::uuid IS NOT NULL THEN assignment_generation END ASC NULLS LAST,
             attempt_id
    LIMIT $5
)
SELECT b.*, head.state->>'status' AS attempt_status,
       (SELECT count(*) FROM observation_events e
        WHERE e.attempt_id=b.attempt_id AND e.recorded_at_ms BETWEEN $3 AND $4
          AND (e.decision->>'kind' IN ('append','unresolved') OR e.record#>>'{body,kind,kind}'='gap')
          AND e.decision#>>'{supersedes,event_id}' IS NULL
          AND (e.decision->>'kind'='unresolved' OR e.record#>>'{body,kind,kind}'='gap')
       ) AS unresolved
FROM bounded b
LEFT JOIN profiled_authority_hot head USING(attempt_id)
ORDER BY CASE WHEN $2::uuid IS NOT NULL THEN b.assignment_generation END ASC NULLS LAST,
         b.attempt_id;
