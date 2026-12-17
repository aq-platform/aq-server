-- A child created before root propagation can still be waiting on the queue
-- despite an exact release. Recover only the replay identity, never authority.
SELECT x.operation_id
FROM playbook_host_operations o
JOIN playbook_effects e USING(namespace_id,generation,intent_id,operation_id,command_name)
JOIN aq_playbooks.inspection_rows r
  ON r.namespace='aq/'||e.namespace_id::text||'/'||e.generation::text
 AND r.kind='runs' AND r.item_key=e.run_id AND r.run_id=e.run_id
JOIN aq_playbooks.inspection_rows i
  ON i.namespace=r.namespace AND i.kind='effects' AND i.item_key=e.intent_id AND i.run_id=e.run_id
JOIN playbook_outbox b ON b.namespace_id=e.namespace_id AND b.generation=e.generation
 AND b.engine_receipt->'runs'=jsonb_build_array(r.public_value->>'root')
 AND b.engine_receipt->'result_ready'=o.request->'result_ready'
JOIN delivery_external_merge_replays q ON q.event_id=b.event_id
JOIN delivery_external_merges x ON x.operation_id=q.operation_id
JOIN delivery_merge_evidence m ON m.operation_id=x.operation_id
WHERE o.operation_id=$1 AND o.request=$2 AND o.status='running'
  AND o.command_name='pull_request.merge' AND o.subject_id=x.task_id::text
  AND o.namespace_id=$3 AND o.generation=$4
  AND e.status='accepted' AND e.run_id LIKE 'sha256:%'
  AND r.public_value->>'status'='waiting' AND r.public_value->>'parent' IS NOT NULL
  -- An accepted call may be shown as unknown after a lost host reply.
  -- Both still name the very same uncompleted, uncancelled handle.
  AND i.public_value->>'status' IN ('accepted','unknown')
  AND i.public_value @> jsonb_build_object('id',e.intent_id,'run',e.run_id,'command',o.command_name,
                  'handle',o.operation_id,'cancel_requested',false,'cancel_dispatched',false)
  AND b.producer='aq.host.bridge@1' AND b.status='engine_accepted' AND b.fanout_complete
  AND x.receipt#>>'{merged,fit}'='exact' AND x.operation_id<>o.operation_id
  AND (m.task_id,m.attempt_id,m.result_id)=(x.task_id,x.attempt_id,x.report_id)
  AND m.project_id::text=o.request->>'project' AND x.report_id::text=o.request->>'result_id'
  AND x.attempt_id::text=o.request->>'attempt_id' AND m.expected_head_sha=o.request->>'expected_head_sha'
  AND m.pull_request::text=o.request->>'pull_request'
  AND EXISTS (SELECT FROM delivery_admission_holds h JOIN delivery_admission_releases a USING(hold_id)
              WHERE h.project_id=m.project_id AND h.task_id=x.task_id AND h.mode='queue'
                AND a.result_id=x.report_id AND a.pull_request=m.pull_request AND a.published_head=m.expected_head_sha)
  AND NOT EXISTS (SELECT FROM delivery_approved_merge_dispatches WHERE result_id=x.report_id)
  AND NOT EXISTS (SELECT FROM delivery_decisions WHERE result_id=x.report_id)
  AND NOT EXISTS (SELECT FROM review_subjects s JOIN human_decision_requests d USING(subject_digest)
                  WHERE s.report_id=x.report_id AND d.state='pending')
  AND NOT EXISTS (SELECT FROM profiled_auto_settlements WHERE report_id=x.report_id)
