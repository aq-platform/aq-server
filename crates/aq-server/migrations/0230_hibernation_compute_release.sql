-- H5 retained parking releases compute. A predecessor whose RetainedSuspended
-- parking report AQ recorded, and whose own guardian's stopped-writer proof
-- (the Started owner's exact `aq.native-stopped` receipt with kernel ECHILD)
-- AQ recorded, no longer occupies its slot or its machine. The predecessor
-- keeps its task claim and its open wait: the claim moves only through the
-- native successor handoff once the wait's outcome is ready. A parking report
-- alone is a worker claim and releases nothing.
CREATE FUNCTION hibernation_parked_stopped(attempt UUID, owner_node UUID)
RETURNS BOOLEAN LANGUAGE SQL STABLE AS $$
 SELECT COALESCE(EXISTS(
  SELECT 1 FROM hibernation_suspensions p
  JOIN execution_attempts a ON a.attempt_id=p.predecessor_attempt_id
  JOIN profiled_launches l ON l.attempt_id=p.predecessor_attempt_id
  JOIN profiled_authority_hot h ON h.attempt_id=p.predecessor_attempt_id
  JOIN profiled_started_receipts started ON started.attempt_id=p.predecessor_attempt_id
  JOIN profiled_stopped_receipts stopped ON stopped.attempt_id=p.predecessor_attempt_id
  JOIN profiled_owner_journals j ON j.attempt_id=p.predecessor_attempt_id
  WHERE p.predecessor_attempt_id=attempt AND p.predecessor_node_id=owner_node
   AND a.node_id=owner_node AND a.kind='profiled_v1'
   AND p.phase IN ('parked_retained','continued','acknowledged')
   AND p.parking#>>'{disposition,kind}'='retained_suspended'
   AND p.checkpoint IS NOT NULL
   AND p.intent#>>'{binding,attempt_id}'=attempt::TEXT
   AND p.parking->'binding'=p.intent->'binding'
   AND started.node_id=owner_node AND stopped.node_id=owner_node
   AND h.state->>'status'='finished'
   AND h.state->'stop'=jsonb_build_object('kind','stopped','receipt',jsonb_build_object(
    'id','aq.native-stopped/'||attempt::TEXT,'version','1','digest',encode(sha256(stopped.receipt_bytes),'hex')))
   AND j.binding=l.launch_binding AND j.phase='stopped'
   AND convert_from(stopped.request_bytes,'UTF8')::JSONB#>'{evidence,binding}'=l.launch_binding
   AND convert_from(stopped.request_bytes,'UTF8')::JSONB#>>'{evidence,disposition,kind}'='stopped'
   AND convert_from(stopped.request_bytes,'UTF8')::JSONB#>>'{evidence,disposition,grant_id}'=h.state#>>'{grant,grant_id}'
   AND convert_from(stopped.proof_bytes,'UTF8')::JSONB=convert_from(stopped.request_bytes,'UTF8')::JSONB->'proof'
   AND convert_from(stopped.proof_bytes,'UTF8')::JSONB#>>'{observation,phase}'='stopped'
   AND convert_from(stopped.proof_bytes,'UTF8')::JSONB#>'{observation,kernel_wait_echild}'='true'::JSONB
   AND stopped.proof_digest=encode(sha256(stopped.proof_bytes),'hex')
   AND convert_from(stopped.proof_bytes,'UTF8')::JSONB#>'{observation,guardian}'=convert_from(started.request_bytes,'UTF8')::JSONB#>'{observation,guardian}'
   AND convert_from(stopped.proof_bytes,'UTF8')::JSONB#>'{observation,pane}'=convert_from(started.request_bytes,'UTF8')::JSONB#>'{observation,pane}'
 ),FALSE)
$$;

-- Same proof as 0135, plus the parked stopped predecessor above.
CREATE OR REPLACE FUNCTION native_attempt_holds_compute(attempt UUID, owner_node UUID)
RETURNS BOOLEAN LANGUAGE plpgsql STABLE AS $$
DECLARE held BOOLEAN; attempt_kind TEXT; status TEXT;
BEGIN
 SELECT a.holds_task,a.kind,h.state->>'status' INTO held,attempt_kind,status
 FROM execution_attempts a LEFT JOIN profiled_authority_hot h USING(attempt_id)
 WHERE a.attempt_id=attempt AND a.node_id=owner_node;
 IF NOT FOUND OR NOT held THEN RETURN FALSE; END IF;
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

-- Same proof as 0135; a parked stopped predecessor needs no typed witness:
-- its proof is the SQL join above and it never runs again.
CREATE OR REPLACE FUNCTION native_compute_reuse_proven(attempt UUID, owner_node UUID)
RETURNS BOOLEAN LANGUAGE SQL STABLE AS $$
 SELECT NOT native_attempt_holds_compute(attempt,owner_node)
 AND (NOT EXISTS(SELECT 1 FROM execution_attempts WHERE attempt_id=attempt AND holds_task)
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

-- The stored release (0185) follows the parking report too: whichever of the
-- parking report and the stopped receipt lands last makes the proof true.
CREATE FUNCTION hibernation_compute_refresh() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE was BOOLEAN; released_now BOOLEAN;
BEGIN
 SELECT released INTO was FROM execution_attempt_compute
  WHERE attempt_id=NEW.predecessor_attempt_id AND node_id=NEW.predecessor_node_id FOR UPDATE;
 IF NOT FOUND THEN RETURN NULL; END IF;
 released_now:=NOT native_attempt_holds_compute(NEW.predecessor_attempt_id,NEW.predecessor_node_id);
 IF released_now IS DISTINCT FROM was THEN
  UPDATE execution_attempt_compute SET released=released_now WHERE attempt_id=NEW.predecessor_attempt_id;
 END IF;
 RETURN NULL;
END $$;
CREATE TRIGGER hibernation_compute_refresh AFTER INSERT OR UPDATE OF phase,parking,checkpoint ON hibernation_suspensions
 FOR EACH ROW EXECUTE FUNCTION hibernation_compute_refresh();

-- The one native successor that received the predecessor's task claim. Set in
-- the successor's publication transaction, never changed: only this attempt
-- may receive the continuation.
ALTER TABLE hibernation_suspensions ADD COLUMN handoff_attempt_id UUID REFERENCES execution_attempts(attempt_id);
CREATE UNIQUE INDEX hibernation_handoff ON hibernation_suspensions (handoff_attempt_id) WHERE handoff_attempt_id IS NOT NULL;
CREATE FUNCTION hibernation_handoff_immutable() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
 IF OLD.handoff_attempt_id IS NOT NULL AND NEW.handoff_attempt_id IS DISTINCT FROM OLD.handoff_attempt_id THEN
  RAISE EXCEPTION 'hibernation handoff successor is immutable' USING ERRCODE='23514';
 END IF;
 IF NEW.successor_attempt_id IS NOT NULL AND NEW.handoff_attempt_id IS NOT NULL
    AND NEW.successor_attempt_id<>NEW.handoff_attempt_id THEN
  RAISE EXCEPTION 'continuation must attach to the handoff successor' USING ERRCODE='23514';
 END IF;
 RETURN NEW;
END $$;
CREATE TRIGGER hibernation_handoff_immutable BEFORE UPDATE ON hibernation_suspensions
 FOR EACH ROW EXECUTE FUNCTION hibernation_handoff_immutable();

UPDATE meta SET value='230' WHERE key='state_format_version';
