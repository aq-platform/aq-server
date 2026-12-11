SELECT d.*, e.state AS evaluation_state, o.outcome AS comment_outcome,
       reviewed.report_id AS reviewed_report, reviewed.result_id AS reviewed_result,
       reviewed.report_revision AS reviewed_revision, d.delivery->>'kind' AS delivery_kind,
       COALESCE(hot.state#>>'{stop,kind}'='stopped',false) AS stopped,
       current.report_id AS current_report, current.result_id AS current_result,
       current.report_revision AS current_revision, current.submitted_at_ms AS failed_at_ms,
       h.attempt_id AS holder,
       EXISTS(SELECT FROM profiled_replacement_releases r
              WHERE (r.attempt_id,r.task_id)=(d.attempt_id,d.task_id)) AS released,
       d.attempt_id=(SELECT a.attempt_id FROM execution_attempts a
          WHERE a.task_id=d.task_id
          ORDER BY COALESCE((a.state#>>'{offer,binding,assignment_generation}')::bigint,
                           (a.state#>>'{offer,attempt,generation}')::bigint) DESC NULLS LAST,
                   a.attempt_id DESC LIMIT 1) AS latest,
       EXISTS(SELECT FROM checkpoint_continuation_requests r
              WHERE r.predecessor=d.attempt_id) AS continuation_requested,
       (EXISTS(SELECT FROM hibernation_suspensions s WHERE s.wait_id=d.wait_id
               AND s.predecessor_attempt_id=d.attempt_id AND s.phase='parked_retained')
           OR EXISTS(SELECT FROM agent_wait_suspensions s WHERE s.wait_id=d.wait_id
               AND s.attempt_id=d.attempt_id AND s.disposition='suspended')) AS parked
FROM checkpoint_evaluations e
JOIN question_decisions d USING(decision_id)
JOIN question_checkpoints c USING(decision_id)
JOIN result_revision_pins reviewed ON (reviewed.report_id,reviewed.report_revision)=(c.report_id,c.report_revision)
LEFT JOIN execution_attempts h ON h.task_id=d.task_id AND h.holds_task
LEFT JOIN profiled_authority_hot hot ON hot.attempt_id=h.attempt_id
LEFT JOIN profiled_result_heads head ON head.attempt_id=COALESCE(h.attempt_id,d.attempt_id)
JOIN result_revision_pins current ON current.report_id=COALESCE(head.report_id,c.report_id)
LEFT JOIN checkpoint_comment_outcomes o ON o.operation_id=d.answer_operation_id AND o.decision_id=d.decision_id
WHERE e.decision_id=$1 AND e.answer_revision=$2 AND d.decision_revision=e.answer_revision
  AND d.state='answered' AND d.receipt_digest IS NOT NULL
  AND (reviewed.project_id,reviewed.task_id)=(d.project_id,d.task_id)
  AND (current.project_id,current.task_id)=(d.project_id,d.task_id)
FOR UPDATE OF e,d
