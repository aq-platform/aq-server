-- Available-slot operations have no local hold timestamp.
SET LOCAL lock_timeout = '5s';
ALTER TABLE held_slot_diagnostics DROP CONSTRAINT held_slot_diagnostics_check,
    ADD CONSTRAINT held_slot_diagnostics_dispatch_scope CHECK (
        unavailable_reason IS NOT NULL OR (receiver_boot_id IS NOT NULL AND project_id IS NOT NULL)
    );

-- The verified diagnostic receipt is the physical proof for compute. Keep its
-- identity separately from the native stopped acknowledgement used by result
-- and terminal-retention owners, which can still accept their original replay.
CREATE TABLE held_slot_stop_proofs (
    attempt_id UUID PRIMARY KEY REFERENCES execution_attempts(attempt_id),
    operation_id UUID NOT NULL UNIQUE REFERENCES held_slot_diagnostics(operation_id)
);

CREATE FUNCTION held_slot_compute_blockers(hot JSONB) RETURNS TEXT[]
LANGUAGE SQL IMMUTABLE AS $$
 SELECT array_remove(ARRAY[
  CASE WHEN hot#>>'{effects,kind}'='pending' THEN 'effects_pending'
       WHEN hot#>>'{effects,kind}' IS DISTINCT FROM 'quiescent' THEN 'effects_unknown' END,
  CASE WHEN hot#>>'{retention,kind}' IS DISTINCT FROM 'retained' THEN 'source_not_retained' END
 ],NULL)
$$;

CREATE OR REPLACE FUNCTION native_attempt_holds_compute(attempt UUID, owner_node UUID)
RETURNS BOOLEAN LANGUAGE plpgsql STABLE AS $$
DECLARE held BOOLEAN; attempt_kind TEXT; status TEXT; hot JSONB; diagnosed BOOLEAN;
BEGIN
 SELECT a.holds_task,a.kind,h.state->>'status',h.state,p.operation_id IS NOT NULL
 INTO held,attempt_kind,status,hot,diagnosed
 FROM execution_attempts a LEFT JOIN profiled_authority_hot h USING(attempt_id)
 LEFT JOIN held_slot_stop_proofs p USING(attempt_id)
 WHERE a.attempt_id=attempt AND a.node_id=owner_node;
 IF NOT FOUND OR NOT held THEN RETURN FALSE; END IF;
 -- The authenticated diagnosis proves stop for this cancellation. Keep
 -- compute fenced until the existing effects and source owners both settle.
 IF diagnosed THEN RETURN cardinality(held_slot_compute_blockers(hot))>0; END IF;
 -- Neither stopped proof can be valid outside Finished. Avoid planning the
 -- historical proof joins on every active-attempt count in the Swarm read.
 IF attempt_kind<>'profiled_v1' OR status IS DISTINCT FROM 'finished' THEN RETURN TRUE; END IF;
 IF hibernation_parked_stopped(attempt,owner_node) THEN RETURN FALSE; END IF;
 RETURN NOT profiled_compute_stopped_valid(attempt,owner_node)
   AND NOT EXISTS(SELECT 1 FROM lost_attempt_releases l
    JOIN profiled_authority_hot h USING(attempt_id)
    WHERE l.attempt_id=attempt AND l.node_id=owner_node
     AND h.state->>'status'='finished'
     AND h.state->'stop'=jsonb_build_object('kind','stopped','receipt',jsonb_build_object(
      'id','aq.lost-attempt-release/'||attempt::text,'version','1','digest',l.receipt_digest)));
END $$;

-- Diagnosed and parked stops are backed by durable records and need no
-- transaction-local phase witness.
CREATE OR REPLACE FUNCTION native_compute_reuse_proven(attempt UUID, owner_node UUID)
RETURNS BOOLEAN LANGUAGE SQL STABLE AS $$
 SELECT NOT native_attempt_holds_compute(attempt,owner_node)
 AND (NOT EXISTS(SELECT 1 FROM execution_attempts WHERE attempt_id=attempt AND holds_task)
  OR EXISTS(SELECT 1 FROM held_slot_stop_proofs p JOIN execution_attempts a USING(attempt_id)
   WHERE p.attempt_id=attempt AND a.node_id=owner_node)
  OR hibernation_parked_stopped(attempt,owner_node)
  OR EXISTS(SELECT 1 FROM lost_attempt_releases l JOIN profiled_authority_hot h USING(attempt_id)
   WHERE l.attempt_id=attempt AND l.node_id=owner_node AND h.state->>'status'='finished'
    AND h.state->'stop'=jsonb_build_object('kind','stopped','receipt',jsonb_build_object(
     'id','aq.lost-attempt-release/'||attempt::text,'version','1','digest',l.receipt_digest)))
  OR EXISTS(SELECT 1 FROM profiled_phase_execution_grants g
   JOIN profiled_stopped_receipts s USING(attempt_id) JOIN profiled_v2_proposals p USING(attempt_id)
   WHERE g.attempt_id=attempt AND profiled_compute_stopped_valid(attempt,owner_node)
    AND COALESCE(NULLIF(current_setting('aq.compute_stopped',true),'')::JSONB,'{}'::JSONB)->attempt::text
     =jsonb_build_object('kind',CASE p.proposal#>>'{negotiation,contract,id}'
      WHEN 'aq.admission.preparation-v2-contract' THEN 'phase_execution_v2'
      WHEN 'aq.admission.preparation-v2-contract.interactive-long-v1' THEN 'phase_execution_v2'
      WHEN 'aq.admission.preparation-registry-refresh-v1-contract' THEN 'phase_refresh_execution_v1'
      WHEN 'aq.admission.preparation-registry-refresh-v1-contract.interactive-long-v1' THEN 'phase_refresh_execution_v1'
      ELSE 'unsupported' END,'execution',g.receipt_digest,'stopped_ack',s.phase_ack_digest)))
$$;

-- Recompute on first proof and on subsequent hot authority changes (0185).
CREATE TRIGGER held_slot_compute_refresh AFTER INSERT ON held_slot_stop_proofs
 FOR EACH ROW EXECUTE FUNCTION execution_attempt_compute_refresh();

RESET lock_timeout;
UPDATE meta SET value='245' WHERE key='state_format_version';
