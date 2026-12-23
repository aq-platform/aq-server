-- Only re-announce a finished legacy replay where the child missed its
-- parent event, reached the queue fence, and never enqueued a merge.
-- The original dequeue, result, delivery decision and receipt remain intact.
($6::boolean AND d.reason='not_mergeable' AND d.decision='held'
 AND t.emitted_event_id=q.event_id AND t.emitted_result_id=x.report_id
 AND d.decided_at_ms<=q.queued_at_ms
 AND NOT EXISTS (SELECT FROM delivery_admission_active_holds a
                 WHERE a.project_id=m.project_id AND a.task_id=x.task_id)
 AND EXISTS (
    SELECT FROM playbook_outbox b
    JOIN playbook_host_operations o USING(namespace_id,generation)
    JOIN playbook_effects e USING(namespace_id,generation,intent_id)
    WHERE b.event_id=q.event_id AND b.namespace_id=$4 AND b.generation=$5
      AND b.producer='aq.host.bridge@1' AND b.status='engine_accepted' AND b.fanout_complete
      AND b.engine_receipt#>>'{result_ready,result_id}'=x.report_id::text
      AND b.engine_receipt#>>'{result_ready,attempt_id}'=x.attempt_id::text
      AND b.engine_receipt#>>'{result_ready,task_id}'=x.task_id::text
      AND b.engine_receipt#>>'{result_ready,project_id}'=m.project_id::text
      AND jsonb_array_length(b.engine_receipt->'runs')=1
      AND playbook_run_finished($4,$5,b.engine_receipt#>>'{runs,0}')
      AND playbook_run_finished($4,$5,e.run_id)
      AND e.run_id LIKE 'sha256:%' AND e.operation_id=o.operation_id
      AND o.subject_id=x.task_id::text AND o.command_name='pull_request.merge'
      AND o.status='not_mergeable' AND o.created_at_ms>=t.emitted_at_ms
      AND o.completed_at_ms IS NOT NULL
      AND o.request->>'answer_note' LIKE 'supervisor_dequeued:%'
      AND o.request->>'expected_head_sha'=m.expected_head_sha
      AND o.request->>'pull_request'=m.pull_request::text
      AND o.request#>>'{result_ready,result_id}'=x.report_id::text
      AND o.request#>>'{result_ready,attempt_id}'=x.attempt_id::text
      AND NOT (o.request ?| array['external_merge_replay','queue_enqueue','delivery_admission_started'])
 )
 AND NOT EXISTS (
    SELECT FROM playbook_host_operations o
    WHERE o.subject_id=x.task_id::text AND o.status='running'
 )
 AND NOT EXISTS (
    SELECT FROM playbook_outbox prev
    WHERE prev.namespace_id=$4 AND prev.generation=$5
      AND prev.engine_receipt->>'recovered_external_merge'=q.operation_id::text
      AND prev.engine_receipt->>'recovered_by'=q.event_id::text
 ))
