-- A protected merge with required checks supersedes the check conflict
-- recorded for an older head of this result's own PR before the hold.
(d.decision='held' AND d.reason='policy'
 AND d.task_id=m.task_id AND d.decided_at_ms<=m.observed_at_ms
 AND x.receipt#>>'{merged,fit}' IN ('exact','updated')
 AND x.receipt#>>'{merged,required_checks,0}' IS NOT NULL
 AND (
     SELECT o.status='conflict'
       AND o.request->>'pull_request'=m.pull_request::text
       AND current_binding_json(COALESCE(o.request->'check_target',m.target))=current_binding_json(m.target)
       AND COALESCE(o.request->>'pull_request_head',o.request->>'result_head')
           <> x.receipt#>>'{merged,pull_request_head}'
     FROM playbook_host_operations o
     WHERE o.subject_id=m.task_id::text AND o.command_name='pull_request.await_checks'
       AND NOT o.request?'external_merge_replay'
       AND o.request#>>'{result_ready,project_id}'=m.project_id::text
       AND o.request#>>'{result_ready,attempt_id}'=m.attempt_id::text
       AND o.request#>>'{result_ready,result_id}'=m.result_id::text
       AND o.completed_at_ms<=d.decided_at_ms
     ORDER BY o.completed_at_ms DESC,o.operation_id DESC LIMIT 1
 ) IS TRUE)
