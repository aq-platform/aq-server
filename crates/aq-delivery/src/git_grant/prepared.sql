-- Tie the inherited lease to a confirmed predecessor of this very task.
SELECT g.lease, g.base, p.report_id
FROM execution_attempts a
JOIN profiled_authority_hot h USING(attempt_id)
JOIN profiled_launches l USING(attempt_id)
JOIN delivery_git_grants g USING(attempt_id)
JOIN profiled_result_heads r USING(attempt_id)
JOIN delivery_decisions d ON d.result_id=r.report_id AND d.task_id=a.task_id
JOIN delivery_pushed_results p ON p.task_ref=g.task_ref AND p.head=g.lease
JOIN execution_attempts prev ON prev.attempt_id=p.attempt_id AND prev.task_id=a.task_id
JOIN delivery_git_grants pg ON pg.attempt_id=prev.attempt_id AND pg.repository_id=g.repository_id
JOIN profiled_launches pl ON pl.attempt_id=prev.attempt_id
WHERE a.attempt_id=$1 AND a.task_id=$2 AND a.holds_task AND r.report_id=$3
  AND g.repository_id=$4 AND g.task_ref=$5
  -- A successful no-edit report can inherit the exact base itself.
  AND CASE WHEN $8 THEN g.lease=g.base AND NOT g.update_from_main
           ELSE g.update_from_main AND g.lease<>g.base END
  AND g.base=l.execution_spec#>>'{source,resolved_object,hex}'
  AND l.execution_spec#>>'{source,project_id}'=$6
  AND current_binding_generation(g.repository_id,(l.execution_spec#>>'{source,repository_binding_generation}')::bigint)::text=$7
  AND current_binding_generation(g.repository_id,(pl.execution_spec#>>'{source,repository_binding_generation}')::bigint)::text=$7
  AND pg.task_ref=g.task_ref AND NOT prev.holds_task AND p.source_receipt_id IS NULL
  AND d.decision='held' AND d.reason='policy'
  AND h.state#>'{grant,binding}'=l.launch_binding AND h.state->'revoked'='false'::jsonb
  AND h.state->>'cancellation_id' IS NULL AND h.state#>>'{stop,kind}'='stopped'
  AND h.state#>>'{retention,kind}'='pending' AND h.state#>>'{effects,kind}'='quiescent'
  AND NOT EXISTS(SELECT FROM source_transfers WHERE attempt_id=$1)
  AND NOT EXISTS(SELECT FROM delivery_pushed_results WHERE attempt_id=$1)
  AND NOT EXISTS(SELECT FROM task_workspace_git_grants WHERE attempt_id=$1)
  AND NOT EXISTS(SELECT FROM environment_try_refs WHERE attempt_id=$1)
  AND NOT EXISTS(SELECT FROM execution_attempts other WHERE other.task_id=$2
                 AND other.attempt_id NOT IN ($1,prev.attempt_id)
                 AND (other.holds_task OR NOT profiled_never_granted_valid(other.attempt_id)))
FOR SHARE OF g,d,p,pg
