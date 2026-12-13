SELECT a.attempt_id AS attempt, a.task_id AS task,
       (l.execution_spec#>>'{lifecycle,project_id}')::uuid AS project,
       (l.execution_spec#>>'{task,workspace_id}')::uuid AS workspace,
       (l.execution_spec#>>'{source,repository_id}')::uuid AS repository,
       r.report_id AS report, r.report_digest AS revision,
       g.attempt_id IS NOT NULL AS git_granted,
       (auto.disposition='possible' AND
         (ancestry.report_id IS NOT NULL OR auto.evidence#>'{delivery,landing}' IS NOT NULL)) IS TRUE AS ancestry_dispatched,
       GREATEST((convert_from(s.receipt_bytes,'UTF8')::jsonb->>'recorded_at_ms')::bigint,
                (convert_from(r.receipt_bytes,'UTF8')::jsonb->>'recorded_at_ms')::bigint) AS result_at,
       d.reason AS delivery_hold, auto.reason AS settlement_hold, auto.updated_at_ms AS settlement_at,
       (auto.disposition='held' AND auto.reason='delivery_unpublished') IS TRUE AS can_integrate,
       op.operation_id AS publication, op.status AS publication_status,
       COALESCE((SELECT p.operation_id FROM retained_publication_redispatches p
          WHERE p.report_id=r.report_id AND NOT EXISTS(
              SELECT 1 FROM retained_publication_redispatches n WHERE n.previous_operation_id=p.operation_id)),
          (SELECT operation_id FROM retained_publication_dispatches WHERE report_id=r.report_id)) AS dispatch,
       op.created_at_ms AS publication_at, op.note AS publication_note,
       merge_op.operation_id AS merge_operation, merge_op.created_at_ms AS merge_at,
       (merge_op.request->>'queue_deadline_at_ms')::bigint AS merge_deadline,
       merge_op.request->>'pull_request' AS merge_pr,
       CASE WHEN EXISTS(SELECT 1 FROM playbook_outbox e
           WHERE e.event_id=dt.emitted_event_id AND e.status='unknown')
       THEN dt.emitted_event_id END AS held_event,
       w.report_id IS NOT NULL AS destination_waiting, w.next_check_ms AS destination_next_check,
       (SELECT dd.operation_id FROM delivery_destinations dd WHERE dd.repository_id=w.repository_id
          AND lower(dd.target)=w.target ORDER BY dd.operation_id LIMIT 1) AS destination_owner
FROM execution_attempts a
JOIN profiled_launches l USING (attempt_id)
JOIN profiled_authority_hot hot USING (attempt_id)
JOIN profiled_stopped_receipts s USING (attempt_id)
JOIN profiled_result_heads h USING (attempt_id)
JOIN profiled_result_reports r USING (attempt_id, report_id)
LEFT JOIN profiled_auto_settlements auto USING (attempt_id, report_id)
LEFT JOIN delivery_git_grants g ON g.attempt_id=a.attempt_id
LEFT JOIN delivery_ancestry_receipts ancestry ON ancestry.report_id=r.report_id AND ancestry.attempt_id=a.attempt_id
LEFT JOIN delivery_decisions d ON d.result_id=r.report_id AND d.task_id=a.task_id
LEFT JOIN delivery_tasks dt ON dt.task_id=a.task_id AND dt.emitted_result_id=r.report_id
LEFT JOIN profiled_publication_waiters w ON w.report_id=r.report_id
LEFT JOIN LATERAL (
    SELECT o.operation_id,o.status,o.created_at_ms,o.request->>'answer_note' AS note
    FROM playbook_host_operations o
    JOIN delivery_pushed_results p ON p.report_id=r.report_id AND p.attempt_id=a.attempt_id
    WHERE o.subject_id=a.task_id::text AND o.command_name='branch.publish'
      AND o.request#>>'{result_ready,result_id}'=r.report_id::text
      AND o.request#>>'{result_ready,attempt_id}'=a.attempt_id::text
      AND o.request#>>'{result_ready,task_id}'=a.task_id::text
      AND o.request#>>'{result_ready,project_id}'=l.execution_spec#>>'{lifecycle,project_id}'
      AND o.request->>'result_head'=p.head
    ORDER BY o.created_at_ms DESC,o.operation_id DESC LIMIT 1
) op ON true
LEFT JOIN LATERAL (
    SELECT o.operation_id,o.created_at_ms,o.request
    FROM playbook_host_operations o
    JOIN delivery_pushed_results p ON p.report_id=r.report_id AND p.attempt_id=a.attempt_id
    WHERE o.subject_id=a.task_id::text AND o.command_name='pull_request.merge' AND o.status='running'
      AND o.request#>>'{result_ready,result_id}'=r.report_id::text
      AND o.request#>>'{result_ready,attempt_id}'=a.attempt_id::text
      AND o.request#>>'{result_ready,task_id}'=a.task_id::text
      AND o.request#>>'{result_ready,project_id}'=l.execution_spec#>>'{lifecycle,project_id}'
      AND o.request->>'expected_head_sha'=p.head
    ORDER BY o.created_at_ms DESC,o.operation_id DESC LIMIT 1
) merge_op ON true
WHERE a.kind='profiled_v1' AND a.holds_task AND hot.state#>>'{stop,kind}'='stopped'
  AND hot.state->'revoked'='false'::jsonb AND hot.state->>'cancellation_id' IS NULL
  AND ($1::uuid IS NULL OR r.report_id=$1)
  AND (d.result_id IS NULL OR (d.decision='held' AND
       (d.reason='publication_stuck' OR (g.attempt_id IS NOT NULL AND d.reason='pull_request_head_changed'))))
  AND NOT EXISTS (SELECT 1 FROM profiled_stopped_dispositions x WHERE x.attempt_id=a.attempt_id)
  AND NOT EXISTS (SELECT 1 FROM task_holds_current x WHERE x.task_id=a.task_id)
  AND (auto.report_id IS NULL
       OR (auto.disposition='held' AND auto.reason IN ('delivery_indeterminate','delivery_unpublished'))
       OR (g.attempt_id IS NULL AND (auto.disposition,auto.reason) IN
          (('held','delivery_evidence_missing'),('held','required_check_evidence_missing'),
           ('rework_required','delivery_unpublished')))
       OR (auto.disposition IN ('prepared','possible')
           AND (ancestry.report_id IS NOT NULL OR auto.evidence#>'{delivery,landing}' IS NOT NULL)))
