-- A prior automatic recovery durably recorded the paired Stopped while
-- comparing its original acknowledgement. Only a different receiver boot
-- with the acknowledgement capability can finish that same interrupted job.
SELECT d.target
FROM execution_attempt_compute c
JOIN execution_attempts a USING(attempt_id,node_id)
JOIN profiled_authority_hot h USING(attempt_id)
JOIN profiled_cancelled_settlements cancelled USING(attempt_id)
JOIN profiled_stopped_receipts s USING(attempt_id,node_id)
JOIN held_slot_stop_proofs p USING(attempt_id)
JOIN held_slot_diagnostics d ON d.operation_id=p.operation_id AND d.node_id=c.node_id
JOIN worker_receipt_recoveries w ON w.node_id=c.node_id AND w.target=d.target
WHERE c.node_id=$1 AND NOT c.released AND a.holds_task
  AND h.state->>'status'='finished' AND h.state->'revoked'='true'::jsonb
  AND h.state->>'cancellation_id'=cancelled.cancellation_id::text
  AND h.state#>>'{stop,receipt,digest}'=cancelled.stop_receipt_digest
  AND d.result#>>'{diagnosis,available_slot,state}'='stopped'
  AND d.hold_since_ms IS NULL AND d.target->>'expected_attempt_id'=a.attempt_id::text
  AND d.receiver_boot_id<>$2 AND d.target->>'boot_id' NOT IN ($2::uuid::text,d.receiver_boot_id::text)
  AND w.actor_id=w.node_id AND w.hold_since_ms IS NULL AND w.receiver_boot_id=d.receiver_boot_id
  AND w.project_id=d.project_id AND w.requested_at_ms>=d.received_at_ms
  AND w.result @> '{"ok":false,"phase":"receipt_recovery","details":{"status":"conflict","refusal":null,
       "inventory_contract":"receipt-inventory-v2","replayed":{"stopped":false,"result":false},
       "release":{"state":"none"},"handoff":{"state":"none"}}}'
  AND (convert_from(s.receipt_bytes,'UTF8')::jsonb->>'recorded_at_ms')::bigint
      BETWEEN w.dispatched_at_ms AND w.received_at_ms
  AND profiled_compute_stopped_valid(a.attempt_id,a.node_id)
  AND NOT EXISTS(SELECT FROM profiled_result_reports r WHERE r.attempt_id=a.attempt_id)
  -- The one continuation can be redelivered with its own operation ID.
  -- Any subsequent attempt, including a refusal, ends automatic recovery.
  AND NOT EXISTS(SELECT FROM worker_receipt_recoveries later
      WHERE later.node_id=$1 AND later.operation_id<>$3 AND later.operation_id<>w.operation_id
        AND ((later.target=d.target AND later.requested_at_ms>=w.requested_at_ms)
          OR (later.result IS NULL AND later.unavailable_reason IS NULL AND later.expires_at_ms>$4)))
  AND NOT EXISTS(SELECT FROM worker_diagnostic_jobs j WHERE j.node_id=$1
       AND j.status IN ('queued','running'))
  AND NOT EXISTS(SELECT FROM held_slot_diagnostics pending WHERE pending.node_id=$1
       AND pending.result IS NULL AND pending.unavailable_reason IS NULL AND pending.expires_at_ms>$4)
ORDER BY w.requested_at_ms LIMIT 1
