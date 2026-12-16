-- The original wait and its engine effect must both still be outstanding.
-- Compare the complete frozen request to avoid racing a dispatch stamp.
UPDATE playbook_host_operations o
SET request=o.request || jsonb_build_object('obsolete_merge_wait',$3::text)
FROM playbook_effects e
JOIN aq_playbooks.inspection_rows r
  ON r.namespace='aq/'||e.namespace_id::text||'/'||e.generation::text
 AND r.kind='runs' AND r.item_key=e.run_id AND r.run_id=e.run_id
JOIN aq_playbooks.inspection_rows i
  ON i.namespace=r.namespace AND i.kind='effects' AND i.item_key=e.intent_id AND i.run_id=e.run_id
WHERE o.operation_id=$1 AND o.request=$2 AND o.status='running'
  AND o.command_name='pull_request.merge' AND o.subject_id=$7::uuid::text
  AND o.namespace_id=$4 AND o.generation=$5
  AND (e.namespace_id,e.generation,e.intent_id,e.operation_id,e.command_name)
    = (o.namespace_id,o.generation,o.intent_id,o.operation_id,o.command_name)
  AND e.status='accepted'
  AND EXISTS (SELECT 1 FROM playbook_outbox event
              WHERE event.namespace_id=e.namespace_id AND event.generation=e.generation
                AND event.producer='aq.host.bridge@1' AND event.status='engine_accepted' AND event.fanout_complete
                AND event.engine_receipt->'runs'=jsonb_build_array(e.run_id)
                AND event.engine_receipt->'result_ready'=o.request->'result_ready')
  AND r.public_value @> jsonb_build_object('id',e.run_id,'root',e.run_id,'status','finishing')
  AND r.public_value->'children'='[]'::jsonb
  AND r.public_value->'parent'='null'::jsonb
  AND r.public_value->'pending'='null'::jsonb
  AND r.public_value->'outcome'='null'::jsonb
  AND i.public_value @> jsonb_build_object('id',e.intent_id,'run',e.run_id,'command',o.command_name,
                  'handle',o.operation_id,'status','unknown','cancel_requested',false,'cancel_dispatched',false)
  AND NOT EXISTS (SELECT 1 FROM aq_playbooks.inspection_rows other
                  WHERE other.namespace=r.namespace AND other.kind='effects' AND other.run_id=e.run_id
                    AND other.item_key<>e.intent_id AND other.public_value->>'status' IS DISTINCT FROM 'completed')
  AND EXISTS (SELECT 1 FROM delivery_external_merge_replays q
              WHERE q.operation_id=$9 AND q.event_id IS NULL FOR UPDATE OF q)
  AND EXISTS (SELECT 1 FROM delivery_admission_holds h
              WHERE h.project_id=$6 AND h.task_id=$7 AND h.mode='queue'
                AND h.activation=jsonb_build_object('result_id',$8::uuid,'pull_request',o.request->'pull_request',
                                                     'published_head',o.request->'expected_head_sha'))
  AND NOT EXISTS (SELECT 1 FROM delivery_decisions WHERE result_id=$8)
  AND NOT EXISTS (SELECT 1 FROM delivery_approved_merge_dispatches WHERE result_id=$8)
  AND NOT EXISTS (SELECT 1 FROM delivery_admission_releases WHERE result_id=$8)
  AND NOT EXISTS (SELECT 1 FROM delivery_merge_queue_recoveries WHERE task_id=$7)
  AND NOT EXISTS (SELECT 1 FROM delivery_branch_refreshes WHERE task_id=$7 AND project_id=$6)
  AND NOT EXISTS (SELECT 1 FROM profiled_auto_settlements WHERE report_id=$8 AND disposition<>'held')
  AND NOT EXISTS (SELECT 1 FROM review_subjects s JOIN human_decision_requests d USING(subject_digest)
                  WHERE s.report_id=$8 AND d.state='pending')
