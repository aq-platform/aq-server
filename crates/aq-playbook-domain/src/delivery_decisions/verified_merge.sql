SELECT to_jsonb(m) FROM delivery_merge_evidence m
JOIN profiled_launches l ON l.attempt_id=m.attempt_id
JOIN profiled_result_reports r ON r.report_id=m.result_id AND r.attempt_id=m.attempt_id
LEFT JOIN delivery_pushed_results p ON p.report_id=m.result_id AND p.attempt_id=m.attempt_id
LEFT JOIN delivery_git_grants g ON g.attempt_id=m.attempt_id
-- Legacy reports retain their source through the transport owner instead of
-- a task ref. Use the report's receipt order, as native settlement does, and
-- let native settlement revalidate its complete owner acknowledgement.
LEFT JOIN LATERAL (
    SELECT t.receipt#>>'{source,hex}' AS head
    FROM jsonb_array_elements_text(COALESCE(
        convert_from(r.report_bytes,'UTF8')::jsonb->'source_receipt_ids','[]'::jsonb
    )) WITH ORDINALITY AS refs(id,position)
    JOIN source_transfers t ON t.import_operation_id::text=refs.id
    WHERE t.attempt_id=m.attempt_id AND t.state='retained' AND t.central_receipt IS NOT NULL
      AND t.repository_id::text=l.execution_spec#>>'{source,repository_id}'
    ORDER BY refs.position LIMIT 1
) retained ON p.head IS NULL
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
