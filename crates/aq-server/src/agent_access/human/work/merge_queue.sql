-- Batch the queue/checks subset of hold_observation.sql for the two list reads.
-- Restrict expensive result/approval checks to fresh observations of these attempts.
SELECT t.task, t.attempt, h.report_id, f.valid_until_ms, f.code
FROM jsonb_to_recordset($1) t(task uuid,attempt uuid,project uuid,workspace uuid,
                             repository uuid,generation bigint,version bigint)
JOIN execution_attempts a ON a.task_id=t.task AND a.attempt_id=t.attempt
JOIN profiled_result_heads h USING(attempt_id)
JOIN work_delivery_observations f ON (f.result_id,f.attempt_id,f.project_id,f.task_id) =
                                      (h.report_id,t.attempt,t.project,t.task)
JOIN delivery_pull_requests pr ON pr.task_id=t.task AND pr.number=f.pull_request
JOIN profiled_authority_hot hot ON hot.attempt_id=t.attempt
JOIN profiled_result_reports report ON (report.attempt_id,report.report_id)=(t.attempt,h.report_id)
LEFT JOIN delivery_decisions verdict ON verdict.result_id=h.report_id AND verdict.task_id=t.task
WHERE (f.code='merge_queued' OR (f.code='checks_running' AND pr.checks_state='pending')) AND NOT f.stale
  AND f.observed_at_ms>0 AND f.observed_at_ms<=$2 AND f.valid_until_ms>$2
  AND f.repository_id=t.repository AND f.binding_generation=t.generation
  AND a.holds_task AND a.kind='profiled_v1'
  AND a.state#>>'{offer,manifest,bindings,project_id}'=t.project::text
  AND pr.state='open' AND (pr.checks_head IS NULL OR pr.checks_head=f.head)
  AND f.head ~ '^[0-9a-f]{40}([0-9a-f]{24})?$'
  AND hot.state#>>'{stop,kind}'='stopped' AND hot.state->>'cancellation_id' IS NULL
  AND convert_from(report.report_bytes,'UTF8')::jsonb->>'outcome'='success'
  AND (verdict.decision IS NULL OR verdict.decision='held')
  AND NOT EXISTS (SELECT 1 FROM profiled_delivery_landings d
                  WHERE d.report_id=h.report_id AND d.attempt_id=t.attempt)
  AND NOT EXISTS (SELECT 1 FROM delivery_merge_evidence d
                  WHERE d.project_id=t.project AND d.task_id=t.task
                    AND d.attempt_id=t.attempt AND d.result_id=h.report_id)
  AND NOT EXISTS (SELECT 1 FROM review_subjects s JOIN human_decision_requests d USING(subject_digest)
                  WHERE s.report_id=h.report_id AND s.project_id=t.project AND s.workspace_id=t.workspace
                    AND s.task_id=t.task AND d.state='pending' AND d.expires_at_ms>$2)
  AND NOT EXISTS (SELECT 1 FROM playbook_host_operations op
                  JOIN playbook_namespaces n USING(namespace_id,generation)
                  WHERE n.project_id=t.project AND n.workspace_id=t.workspace
                    AND op.command_name='decision.request' AND op.status='running'
                    AND ((op.subject_id=t.task::text AND op.subject_revision=t.version)
                         OR op.subject_id=h.report_id::text)
                    AND (op.request->>'expires_at_ms')::bigint>$2 AND (op.request->'choices') ? 'approved')
