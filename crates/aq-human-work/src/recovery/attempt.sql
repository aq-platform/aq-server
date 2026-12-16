-- Use the current binding and current claim only. Status reads and periodic
-- evidence checks must never make a long-stalled task look newly productive.
SELECT r.owner,r.action,r.blocker,d.reason AS delivery_reason,
       CASE WHEN r.action='inspect_source_handoff'
                 AND r.evidence_checked->>'report_id'=head.report_id::text
                 AND r.evidence_checked->>'report_revision' IS NOT DISTINCT FROM pin.report_revision
                 AND r.evidence_checked->>'source_handoff' IN
                    ('no_matching_request','receiver_unavailable','digest_mismatch','receipt_refused',
                     'receipt_still_missing','request_expired','awaiting_receiver')
            THEN r.evidence_checked->>'source_handoff' END AS source_handoff,
       COALESCE(h.comment_id,head.report_id,r.attempt_id) AS identity,
       COALESCE(h.reason,d.reason,'stopped_claim') AS reason,
       r.next_check_at_ms,r.last_checked_at_ms,
       COALESCE((extract(epoch FROM h.held_at)*1000)::bigint,d.decided_at_ms) AS blocked_since,
       greatest((convert_from(stop.receipt_bytes,'UTF8')::jsonb->>'recorded_at_ms')::bigint,
                (convert_from(rep.receipt_bytes,'UTF8')::jsonb->>'recorded_at_ms')::bigint,
                m.observed_at_ms) AS progress,
       CASE WHEN m.observed_at_ms IS NOT NULL AND s.reason='graph_version_conflict'
            THEN 'merged_graph_version_conflict'
            WHEN m.observed_at_ms IS NOT NULL AND d.reason='policy' THEN 'merged_policy_review'
       END AS merged,
       (SELECT q.decision_id FROM question_decisions q JOIN question_checkpoints c USING (decision_id)
        WHERE c.report_id=head.report_id
          AND (q.project_id,q.task_id,q.attempt_id)=(r.project_id,r.task_id,r.attempt_id)
          AND q.state='pending' AND q.expires_at_ms>$3
        ORDER BY q.created_at_ms DESC,q.decision_id LIMIT 1) AS decision_id
FROM task_attempt_recovery r JOIN project_execution_bindings b
  ON (b.project_id,b.revision)=(r.project_id,r.project_revision)
JOIN execution_attempts a ON (a.attempt_id,a.task_id)=(r.attempt_id,r.task_id)
LEFT JOIN task_holds_current h ON (h.project_id,h.task_id,h.attempt_id)=(r.project_id,r.task_id,r.attempt_id)
LEFT JOIN profiled_stopped_receipts stop ON stop.attempt_id=r.attempt_id
LEFT JOIN profiled_result_heads head ON head.attempt_id=r.attempt_id
LEFT JOIN result_revision_pins pin ON pin.report_id=head.report_id
LEFT JOIN profiled_result_reports rep ON (rep.attempt_id,rep.report_id)=(r.attempt_id,head.report_id)
LEFT JOIN delivery_decisions d ON d.result_id=head.report_id AND d.task_id=r.task_id AND d.decision='held'
LEFT JOIN profiled_auto_settlements s ON (s.report_id,s.attempt_id,s.task_id)=(head.report_id,r.attempt_id,r.task_id)
  AND s.disposition='held'
LEFT JOIN LATERAL (
    SELECT max(observed_at_ms) AS observed_at_ms FROM delivery_merge_evidence e
    WHERE a.holds_task AND (e.project_id,e.task_id,e.attempt_id,e.result_id)=(r.project_id,r.task_id,r.attempt_id,head.report_id)
) m ON true
WHERE r.project_id=$1 AND r.task_id=$2 AND r.next_check_at_ms IS NOT NULL
  AND (a.holds_task OR h.reason=r.blocker)
ORDER BY a.holds_task DESC,r.next_check_at_ms,r.attempt_id LIMIT 1
