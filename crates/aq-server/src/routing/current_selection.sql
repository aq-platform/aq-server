-- $1 is the task UUID and $2 is the sequence already read for history.
-- The partial unique index on held tasks gives at most one current attempt.
-- Recheck the sequence in this statement in case a reroute raced the read.
SELECT a.attempt_id, s.selection
FROM execution_attempts a
JOIN profiled_launches l USING (attempt_id)
JOIN intelligence_attempt_selections s USING (attempt_id)
JOIN intelligence_decisions d USING (decision_id)
JOIN admission_source_observations o ON o.observation_id = l.source_observation_id
JOIN project_execution_bindings p ON p.project_id = o.project_id
WHERE a.task_id = $1 AND a.holds_task AND a.kind = 'profiled_v1'
  AND s.selection #>> '{lineage,task_id}' = $1::uuid::text
  AND s.selection #>> '{lineage,project_id}' = p.project_id::text
  AND s.selection #>> '{lineage,workspace_id}' = p.binding ->> 'graph_workspace_id'
  AND (d.authority_project_id IS NULL OR d.authority_project_id = p.project_id)
  AND d.decision #> '{inputs,project,lineage}' = s.selection -> 'lineage'
  AND d.decision #> '{outcome,resolved}' = s.selection
  AND d.decision #> '{inputs,route,sequence}' = to_jsonb($2::bigint)
  AND $2 = (SELECT max(sequence) FROM task_routes WHERE task_id = $1)
