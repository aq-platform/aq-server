WHERE m.result_id=$1 AND m.task_id=$2 AND m.expected_head_sha=COALESCE(p.head,retained.head)
  AND m.project_id::text=l.execution_spec#>>'{lifecycle,project_id}'
  AND m.target#>>'{git,repository_id}'=COALESCE(g.repository_id::text,l.execution_spec#>>'{source,repository_id}')
  AND m.target_ref='refs/heads/'||(m.target->>'default_branch')
  -- An updated head was verified on synced main and its patch was checked
  -- against the retained result. A legacy task-branch receipt has no such proof.
  AND NOT EXISTS (
      SELECT 1 FROM delivery_external_merges x WHERE x.operation_id=m.operation_id
        AND (x.receipt#>>'{merged,pull_request_head}') IS DISTINCT FROM COALESCE(p.head,retained.head)
        AND (x.receipt#>>'{merged,fit}'='updated'
          AND x.receipt#>>'{merged,patches,original_sha256}' IS NOT NULL
          AND x.receipt#>>'{merged,patches,later_sha256}' IS NOT NULL) IS NOT TRUE
  )
ORDER BY m.observed_at_ms DESC,m.operation_id LIMIT 1
