SELECT to_jsonb(candidate) FROM (
SELECT a.task_id AS original_task, d.result_id AS original_result, a.attempt_id,
       b.project_id, (b.binding->>'graph_workspace_id')::uuid AS workspace_id,
       g.repository_id, current_binding_generation(g.repository_id,(l.execution_spec#>>'{source,repository_binding_generation}')::bigint) AS repository_generation,
       pr.number AS pull_request, pr.checks_head AS failing_head,
       jsonb_build_object(
         'source', CASE WHEN failed.command_name='pull_request.merge'
                         AND failed.request->>'answer_note'='merge_group_failed'
                        THEN 'merge_group' ELSE 'pr_checks' END,
         'names', pr.checks_failed, 'log', pr.checks_log_tail,
         'required', check_wait.request->'required') AS failure
FROM delivery_decisions d
JOIN profiled_result_heads h ON h.report_id=d.result_id
JOIN execution_attempts a ON a.attempt_id=h.attempt_id AND a.task_id=d.task_id AND a.holds_task
JOIN nodes n ON n.id=a.node_id AND n.revoked_at IS NULL
JOIN profiled_launches l ON l.attempt_id=a.attempt_id
JOIN profiled_authority_hot ah ON ah.attempt_id=a.attempt_id
JOIN delivery_git_grants g ON g.attempt_id=a.attempt_id
JOIN delivery_pushed_results p ON p.report_id=d.result_id AND p.attempt_id=a.attempt_id
JOIN project_execution_bindings b ON b.project_id=(l.execution_spec#>>'{lifecycle,project_id}')::uuid
JOIN delivery_pull_requests pr ON pr.task_id=a.task_id
LEFT JOIN delivery_branch_refreshes refresh ON refresh.task_id=a.task_id AND refresh.result_head=p.head
LEFT JOIN LATERAL (
    SELECT request FROM playbook_host_operations o
    WHERE o.subject_id=a.task_id::text AND o.command_name='pull_request.await_checks'
      AND o.request#>>'{result_ready,result_id}'=d.result_id::text
      AND o.request#>>'{result_ready,attempt_id}'=a.attempt_id::text
      AND o.request#>>'{result_ready,project_id}'=b.project_id::text
      AND o.request->>'pull_request'=pr.number::text
      AND o.request->>'result_head'=p.head AND o.request?'required'
    ORDER BY completed_at_ms DESC NULLS LAST, o.operation_id DESC LIMIT 1
) check_wait ON TRUE
JOIN LATERAL (
    SELECT o.command_name,o.status,o.request
    FROM playbook_host_operations o
    WHERE o.subject_id=a.task_id::text
      AND o.command_name IN ('pull_request.await_checks','pull_request.merge')
      AND o.request#>>'{result_ready,result_id}'=d.result_id::text
      AND o.request#>>'{result_ready,attempt_id}'=a.attempt_id::text
      AND o.request#>>'{result_ready,project_id}'=b.project_id::text
      AND o.request->>'pull_request'=pr.number::text
      AND COALESCE(o.request->>'result_head',o.request->>'expected_head_sha')=p.head
    ORDER BY COALESCE(o.completed_at_ms,o.created_at_ms) DESC,o.operation_id DESC LIMIT 1
) failed ON TRUE
WHERE d.decision='held' AND d.reason IN ('checks_failed','returns_exhausted','merge_conflict','not_mergeable')
  AND pr.state='open' AND pr.checks_state='failed'
  AND pr.repair_checked_at_ms<=$2
  AND pr.checks_head=COALESCE(refresh.merged_head,refresh.from_head,p.head)
  AND pr.checks_log_head=pr.checks_head AND pr.checks_log_tail IS NOT NULL
  AND p.task_ref='refs/heads/aq/'||a.task_id::text
  AND ((failed.command_name='pull_request.await_checks' AND failed.status='failed')
       OR (failed.command_name='pull_request.merge' AND failed.status='conflict'
           AND failed.request->>'answer_note' IN ('merge_group_failed','head_checks_failed')))
  AND ah.state#>>'{stop,kind}'='stopped' AND ah.state->'revoked'='false'::jsonb
  AND ah.state->>'cancellation_id' IS NULL
  AND NOT EXISTS (SELECT 1 FROM profiled_stopped_dispositions s WHERE s.attempt_id=a.attempt_id)
  AND b.deleted IS NULL AND b.paused IS NULL AND b.binding->'enabled'='true'::jsonb
  AND b.binding->>'repository_id'=g.repository_id::text
  AND (b.binding->>'repository_binding_generation')::bigint=current_binding_generation(g.repository_id,(l.execution_spec#>>'{source,repository_binding_generation}')::bigint)
  AND ($1::uuid IS NULL OR b.project_id=$1)
  AND NOT EXISTS (SELECT 1 FROM task_holds_current t WHERE t.task_id=a.task_id
                  AND t.reason NOT IN ('returns_exhausted','delivery_policy_held','delivery_result_held'))
  AND NOT EXISTS (SELECT 1 FROM delivery_repairs r
      WHERE r.repository_id=g.repository_id AND r.pull_request=pr.number
        AND (r.failing_head=pr.checks_head OR NOT r.finished OR r.escalated))
ORDER BY pr.repair_checked_at_ms,d.decided_at_ms,a.task_id
LIMIT 32
) candidate
