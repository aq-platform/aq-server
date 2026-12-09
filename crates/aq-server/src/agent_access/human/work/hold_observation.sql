WITH holding AS (
    SELECT a.attempt_id, a.session_id, hot.state, h.report_id,
           (convert_from(stopped.receipt_bytes,'UTF8')::jsonb->>'recorded_at_ms')::bigint AS finished_at_ms,
           (convert_from(report.receipt_bytes,'UTF8')::jsonb->>'recorded_at_ms')::bigint AS result_at_ms,
           convert_from(report.report_bytes,'UTF8')::jsonb->>'outcome' AS outcome,
           (convert_from(started.receipt_bytes,'UTF8')::jsonb->>'recorded_at_ms')::bigint AS started_at_ms,
           (choice.decision#>>'{inputs,replacement,predecessor_attempt_id}')::uuid AS predecessor
      FROM execution_attempts a
      JOIN profiled_authority_hot hot USING (attempt_id)
      JOIN profiled_launches l USING (attempt_id)
      JOIN intelligence_decisions choice ON choice.decision_id=l.decision_id
      LEFT JOIN profiled_stopped_receipts stopped USING (attempt_id)
      LEFT JOIN profiled_started_receipts started USING (attempt_id)
      LEFT JOIN profiled_result_heads h USING (attempt_id)
      LEFT JOIN profiled_result_reports report USING (attempt_id,report_id)
     WHERE a.task_id=$2 AND a.attempt_id=$4 AND a.holds_task AND a.kind='profiled_v1'
       AND a.state#>>'{offer,manifest,bindings,project_id}'=$1::uuid::text
),
latest_retry AS (
    SELECT d.disposition, d.response->>'reason' AS reason, d.updated_at, i.predecessor
      FROM owner_task_retry_intents i JOIN dashboard_operations d USING (operation_id)
     WHERE i.operation_id=$11 AND i.project_id=$1 AND i.task_id=$2
)
SELECT h.report_id, h.attempt_id, h.session_id, h.finished_at_ms, h.result_at_ms,
       COALESCE(h.state#>>'{stop,kind}'='stopped' AND h.state->>'cancellation_id' IS NULL, false) AS stopped,
       CASE WHEN h.predecessor IS NOT NULL AND h.state->>'status'='granted'
                 AND h.state#>>'{stop,kind}'='running' AND h.state->>'revoked'='false'
                 AND EXISTS (SELECT 1 FROM execution_attempts previous
                              WHERE previous.task_id=$2 AND previous.attempt_id=h.predecessor
                                AND previous.state#>>'{offer,manifest,bindings,project_id}'=$1::uuid::text)
            THEN h.started_at_ms END AS recovery_started_at_ms,
       LEAST((h.state->>'execution_deadline_ms')::bigint,
             (h.state#>>'{grant,expires_at_ms}')::bigint) AS recovery_deadline_ms,
       backoff.session_id AS retry_session_id,
       backoff.observed_at_ms AS retry_at_ms,
       CASE WHEN retry.predecessor=h.attempt_id
                 AND h.state#>>'{stop,kind}' IN ('stopped','not_started')
                 AND retry.disposition='rejected' AND retry.reason='owner_retry_evidence_wait_expired'
            THEN floor(extract(epoch FROM retry.updated_at)*1000)::bigint
            WHEN retry.disposition IS NULL OR retry.disposition NOT IN ('pending','unknown')
            THEN stalled.observed_at_ms END AS stalled_at_ms,
       review.*, decision.operation_id AS playbook_id, decision.created_at_ms AS decision_at_ms,
       forge.code AS forge_code, forge.observed_at_ms AS forge_at_ms,
       forge.valid_until_ms, forge.stale AS forge_stale, forge.pr_url, forge.checks, forge.queue_position,
       COALESCE(h.outcome='success' AND delivered.report_id IS NULL
         AND ((pushed.head IS NOT NULL AND settlement.disposition IS NULL)
              OR (settlement.disposition='held' AND settlement.reason IN ('workspace_delivery_pending','delivery_evidence_missing')))
         AND verdict.decision IS NULL, false) AS delivery_outstanding
  FROM (SELECT 1) task
  LEFT JOIN holding h ON true
  LEFT JOIN latest_retry retry ON true
  LEFT JOIN delivery_pushed_results pushed ON pushed.report_id=h.report_id AND pushed.attempt_id=h.attempt_id
  LEFT JOIN delivery_decisions verdict ON verdict.result_id=h.report_id AND verdict.task_id=$2
  LEFT JOIN profiled_auto_settlements settlement ON settlement.report_id=h.report_id
                                               AND settlement.attempt_id=h.attempt_id
  LEFT JOIN LATERAL (
      SELECT report_id FROM profiled_delivery_landings d WHERE d.report_id=h.report_id AND d.attempt_id=h.attempt_id
      UNION ALL
      SELECT result_id FROM delivery_merge_evidence d
       WHERE d.project_id=$1 AND d.task_id=$2 AND d.attempt_id=h.attempt_id AND d.result_id=h.report_id
      LIMIT 1
  ) delivered ON true
  LEFT JOIN delivery_pull_requests pr ON pr.task_id=$2
  LEFT JOIN work_delivery_observations forge
         ON (forge.result_id,forge.attempt_id,forge.project_id,forge.task_id)=(h.report_id,h.attempt_id,$1,$2)
        AND (forge.repository_id,forge.binding_generation,forge.pull_request)=($5,$6,pr.number)
        AND pr.state<>'merged' AND (pr.state='open' OR forge.code='branch_missing')
        AND (pr.checks_head IS NULL OR pr.checks_head=forge.head)
        AND forge.head ~ '^[0-9a-f]{40}([0-9a-f]{24})?$'
        AND h.state#>>'{stop,kind}'='stopped' AND h.outcome='success'
        AND h.state->>'cancellation_id' IS NULL
        AND delivered.report_id IS NULL AND (verdict.decision IS NULL OR verdict.decision='held')
  LEFT JOIN LATERAL (
      SELECT d.decision_id AS review_id,d.requester_id,d.sealed_version,d.key_id,d.nonce,d.ciphertext,
             submitted.submitted_at_ms
        FROM review_subjects s JOIN human_decision_requests d USING (subject_digest)
        LEFT JOIN human_decision_submissions submitted USING (decision_id)
       WHERE s.report_id=h.report_id AND s.project_id=$1 AND s.workspace_id=$3 AND s.task_id=$2
         AND d.state='pending' AND d.expires_at_ms>$8
       ORDER BY submitted.submitted_at_ms DESC NULLS LAST, d.decision_id LIMIT 1
  ) review ON true
  LEFT JOIN LATERAL (
      SELECT op.operation_id,op.created_at_ms
        FROM playbook_namespaces n
        JOIN playbook_host_operations op USING (namespace_id,generation)
        JOIN playbook_effects e USING (namespace_id,generation,intent_id)
       WHERE n.project_id=$1 AND n.workspace_id=$3 AND op.command_name='decision.request'
         AND ((op.subject_id=$2::uuid::text AND op.subject_revision=$7)
              OR op.subject_id=h.report_id::text)
         AND op.status='running' AND e.status='accepted'
         AND e.command_name=op.command_name AND e.operation_id=op.operation_id
         AND (op.request->>'expires_at_ms')::bigint>$8
         AND (op.request->'choices') ? 'approved'
         AND (op.request->'responders') ? ('user:' || $10::uuid::text)
         AND NOT playbook_run_finished(n.namespace_id,n.generation,e.run_id)
         AND NOT EXISTS (
             SELECT 1 FROM playbook_outbox o
              WHERE o.namespace_id=n.namespace_id AND o.generation=n.generation
                AND (o.engine_receipt->'runs') ? e.run_id AND o.engine_receipt ? 'result_ready'
                AND ROW(o.engine_receipt#>>'{result_ready,project_id}',o.engine_receipt#>>'{result_ready,task_id}',
                        o.engine_receipt#>>'{result_ready,attempt_id}',o.engine_receipt#>>'{result_ready,result_id}')
                    IS DISTINCT FROM ROW($1::uuid::text,$2::uuid::text,h.attempt_id::text,h.report_id::text)
         )
       ORDER BY op.created_at_ms DESC,op.operation_id LIMIT 1
  ) decision ON true
  LEFT JOIN LATERAL (
      SELECT a.session_id, COALESCE(
          (convert_from(report.receipt_bytes,'UTF8')::jsonb->>'recorded_at_ms')::bigint,
          release.recorded_at_ms
      ) AS observed_at_ms
        FROM execution_attempts a
        LEFT JOIN profiled_result_heads head USING (attempt_id)
        LEFT JOIN profiled_result_reports report USING (attempt_id,report_id)
        LEFT JOIN profiled_replacement_releases release USING (attempt_id)
       WHERE a.attempt_id=$9 AND a.task_id=$2
         AND (a.holds_task AND a.attempt_id=h.attempt_id OR
              NOT a.holds_task AND NOT EXISTS (SELECT 1 FROM execution_attempts current
                                               WHERE current.task_id=$2 AND current.holds_task))
         AND a.state#>>'{offer,manifest,bindings,project_id}'=$1::uuid::text
         AND NOT EXISTS (SELECT 1 FROM execution_attempts other
                          WHERE other.task_id=$2 AND other.kind='profiled_v1'
                            AND other.state#>>'{offer,manifest,bindings,project_id}' IS DISTINCT FROM $1::uuid::text)
  ) backoff ON true
  LEFT JOIN LATERAL (
      SELECT floor(extract(epoch FROM hold.held_at)*1000)::bigint AS observed_at_ms
        FROM task_holds_current hold
        JOIN execution_attempts a ON a.attempt_id=hold.attempt_id AND a.task_id=hold.task_id
        JOIN profiled_authority_hot hot ON hot.attempt_id=a.attempt_id
       WHERE hold.task_id=$2 AND hold.project_id=$1
         AND (a.attempt_id=h.attempt_id OR
              NOT a.holds_task AND NOT EXISTS (SELECT 1 FROM execution_attempts current
                                               WHERE current.task_id=$2 AND current.holds_task))
         AND a.state#>>'{offer,manifest,bindings,project_id}'=$1::uuid::text
         AND hot.state#>>'{stop,kind}' IN ('stopped','not_started')
         AND hold.reason IN ('lineage_retry_budget_exhausted','lineage_cost_budget_exhausted',
             'never_granted_retry_bound_exhausted','replacement_policy_retry_budget_exhausted',
             'replacement_policy_time_budget_exhausted','stall_quarantined')
  ) stalled ON true
