-- An external settlement records verified delivery and releases the attempt's
-- claim. Graph completion and review decisions stay with their owners.
SET LOCAL lock_timeout = '5s';
CREATE TABLE profiled_external_settlements (
 attempt_id UUID PRIMARY KEY REFERENCES execution_attempts(attempt_id),
 report_id UUID NOT NULL UNIQUE REFERENCES profiled_result_reports(report_id),
 operation_id UUID NOT NULL UNIQUE,
 owner_id UUID NOT NULL REFERENCES users(id),
 receipt JSONB NOT NULL CHECK(octet_length(receipt::text)<=16384),
 CHECK(receipt->>'attempt_id' IS NOT DISTINCT FROM attempt_id::text),
 CHECK(receipt->>'report_id' IS NOT DISTINCT FROM report_id::text),
 CHECK(receipt->>'operation_id' IS NOT DISTINCT FROM operation_id::text),
 CHECK(receipt->>'owner_id' IS NOT DISTINCT FROM owner_id::text),
 CHECK(COALESCE(receipt->>'published_head','') ~ '^[0-9a-f]{40}$')
);
CREATE TRIGGER profiled_external_settlement_immutable BEFORE UPDATE OR DELETE ON profiled_external_settlements
 FOR EACH ROW EXECUTE FUNCTION delivery_immutable();
CREATE FUNCTION profiled_external_settlement_guard() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
 IF NOT EXISTS(SELECT 1 FROM users WHERE id=NEW.owner_id AND role='owner')
 OR NOT EXISTS(SELECT 1 FROM execution_attempts a
   JOIN profiled_authority_hot h USING(attempt_id)
   JOIN profiled_stopped_receipts s USING(attempt_id)
   JOIN profiled_result_heads r USING(attempt_id)
   WHERE a.attempt_id=NEW.attempt_id AND a.kind='profiled_v1' AND a.holds_task
   AND r.report_id=NEW.report_id
   AND h.state->>'status'='finished' AND h.state#>>'{stop,kind}'='stopped'
   AND h.state#>>'{stop,receipt,digest}'=NEW.receipt->>'stop_receipt_digest'
   AND encode(sha256(s.receipt_bytes),'hex')=NEW.receipt->>'stop_receipt_digest')
 THEN RAISE EXCEPTION 'external settlement requires a held result with stop proof' USING ERRCODE='23514'; END IF;
 RETURN NEW;
END $$;
CREATE TRIGGER profiled_external_settlement_guard BEFORE INSERT ON profiled_external_settlements
 FOR EACH ROW EXECUTE FUNCTION profiled_external_settlement_guard();
CREATE CONSTRAINT TRIGGER profiled_external_settlement_committed AFTER INSERT ON profiled_external_settlements
 DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION profiled_stopped_disposition_committed();

CREATE OR REPLACE FUNCTION settlement_claim_guard() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
 IF OLD.kind='profiled_v1' AND OLD.holds_task AND NOT NEW.holds_task AND EXISTS(SELECT 1 FROM profiled_authority_hot WHERE attempt_id=OLD.attempt_id)
 AND NOT profiled_never_granted_valid(OLD.attempt_id)
 AND NOT EXISTS(SELECT 1 FROM profiled_replacement_releases WHERE attempt_id=OLD.attempt_id)
 AND NOT EXISTS(SELECT 1 FROM profiled_stopped_dispositions WHERE attempt_id=OLD.attempt_id)
 AND NOT EXISTS(SELECT 1 FROM profiled_external_settlements WHERE attempt_id=OLD.attempt_id)
 AND NOT EXISTS(SELECT 1 FROM profiled_task_completions c JOIN profiled_settlement_evaluations e ON e.operation_id=c.evaluation_operation_id JOIN profiled_verified_releases r ON r.attempt_id=c.attempt_id AND r.release_id=c.release_id WHERE c.attempt_id=OLD.attempt_id AND c.state='confirmed' AND e.disposition='accepted' AND e.operation_id=r.settlement_operation_id AND c.receipt IS NOT NULL AND c.outbox IS NOT NULL)
 AND NOT EXISTS(SELECT 1 FROM profiled_auto_settlements a WHERE a.attempt_id=OLD.attempt_id AND a.disposition='confirmed' AND a.receipt IS NOT NULL)
 THEN RAISE EXCEPTION 'claim remains held until actual Graph completion receipt'; END IF;
 RETURN NEW;
END $$;
-- A terminal disposition is also an owner-verified claim release record.
CREATE OR REPLACE FUNCTION profiled_historical_snapshot_guard() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
 IF OLD.kind='profiled_v1' AND EXISTS(SELECT 1 FROM profiled_authority_hot WHERE attempt_id=OLD.attempt_id)
    AND (NEW.state IS DISTINCT FROM OLD.state OR NEW.execution_deadline_ms IS DISTINCT FROM OLD.execution_deadline_ms)
    AND NOT (
      NOT NEW.holds_task
      AND EXISTS(SELECT 1 FROM profiled_authority_hot h
        JOIN profiled_task_completions c USING(attempt_id)
        JOIN profiled_verified_releases r USING(attempt_id,release_id)
        WHERE h.attempt_id=OLD.attempt_id AND c.state='confirmed'
          AND c.receipt IS NOT NULL AND c.outbox IS NOT NULL
          AND h.state->>'status'='finished' AND h.state#>>'{stop,kind}'='stopped'
          AND h.state#>>'{retention,kind}'='retained' AND h.state#>>'{effects,kind}'='quiescent'
          AND NEW.execution_deadline_ms IS NOT DISTINCT FROM (h.state->>'execution_deadline_ms')::bigint
          AND NEW.state IS NOT DISTINCT FROM OLD.state || (h.state-ARRAY['owner','preparation_operation_id']))
    )
 THEN RAISE EXCEPTION 'hot authority owns current profiled state' USING ERRCODE='23514'; END IF;
 IF OLD.kind='profiled_v1' AND NOT OLD.holds_task AND NEW.holds_task
    AND EXISTS(SELECT 1 FROM profiled_authority_hot WHERE attempt_id=OLD.attempt_id)
 THEN RAISE EXCEPTION 'released profiled claim cannot be reacquired' USING ERRCODE='23514'; END IF;
 IF OLD.kind='profiled_v1' AND OLD.holds_task AND NOT NEW.holds_task
    AND EXISTS(SELECT 1 FROM profiled_authority_hot WHERE attempt_id=OLD.attempt_id)
    AND NOT EXISTS(SELECT 1 FROM profiled_verified_releases WHERE attempt_id=OLD.attempt_id)
    AND NOT EXISTS(SELECT 1 FROM profiled_replacement_releases WHERE attempt_id=OLD.attempt_id)
    AND NOT EXISTS(SELECT 1 FROM profiled_stopped_dispositions WHERE attempt_id=OLD.attempt_id)
    AND NOT EXISTS(SELECT 1 FROM profiled_external_settlements WHERE attempt_id=OLD.attempt_id)
    AND NOT EXISTS(SELECT 1 FROM profiled_auto_settlements a WHERE a.attempt_id=OLD.attempt_id AND a.disposition='confirmed' AND a.receipt IS NOT NULL)
    AND NOT profiled_never_granted_valid(OLD.attempt_id)
 THEN RAISE EXCEPTION 'actual owner-verified release record required' USING ERRCODE='23514'; END IF;
 RETURN NEW;
END $$;
SET LOCAL lock_timeout TO DEFAULT;
UPDATE meta SET value='246' WHERE key='state_format_version';
