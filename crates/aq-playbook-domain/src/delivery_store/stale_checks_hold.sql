-- A protected merge with required checks supersedes the check conflict
-- recorded for an older head of this result's own PR before the hold.
(d.decision='held' AND d.reason='policy'
 AND d.task_id=m.task_id AND d.decided_at_ms<=m.observed_at_ms
 AND x.receipt#>>'{merged,fit}' IN ('exact','updated')
 AND x.receipt#>>'{merged,required_checks,0}' IS NOT NULL
 AND (
     SELECT o.status='conflict'
       AND o.request->>'pull_request'=m.pull_request::text
       AND CASE
         WHEN COALESCE(o.request->'check_target',m.target)=m.target THEN true
         -- As aq_delivery::binding_refs::same_target_sql: only refs changed since.
         WHEN jsonb_typeof(o.request#>'{check_target,git,binding_generation}')='number'
         THEN (o.request->'check_target')-'git'=m.target-'git'
          AND (o.request#>'{check_target,git}')-'binding_generation'=(m.target->'git')-'binding_generation'
          AND (o.request#>>'{check_target,git,binding_generation}')::bigint
              <(m.target#>>'{git,binding_generation}')::bigint
          AND (SELECT count(*) FROM repository_binding_ref_changes c
               WHERE c.repository_id=(m.target#>>'{git,repository_id}')::uuid
                 AND c.generation>(o.request#>>'{check_target,git,binding_generation}')::bigint
                 AND c.generation<=(m.target#>>'{git,binding_generation}')::bigint)
              =(m.target#>>'{git,binding_generation}')::bigint
               -(o.request#>>'{check_target,git,binding_generation}')::bigint
         ELSE false END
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
