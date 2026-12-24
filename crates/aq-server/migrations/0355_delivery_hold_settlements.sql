-- Task aaa2b304: task.retry can release the attempt whose result a delivery
-- hold names. That result stays retained, but it is no longer the task's
-- current revision, so no release can approve it. An owner or supervisor
-- records here, once per hold and result, that it will not be delivered. The
-- row changes no branch, pull request or retained source.
SET LOCAL lock_timeout = '5s';
CREATE TABLE delivery_admission_settlements (
    operation_id UUID PRIMARY KEY,
    hold_id UUID NOT NULL REFERENCES delivery_admission_holds,
    result_id UUID NOT NULL,
    attempt_id UUID NOT NULL,
    evidence TEXT NOT NULL CHECK (length(evidence) BETWEEN 1 AND 2048),
    actor JSONB NOT NULL,
    recorded_at_ms BIGINT NOT NULL CHECK (recorded_at_ms > 0),
    UNIQUE (hold_id, result_id)
);
CREATE INDEX delivery_admission_settlements_result ON delivery_admission_settlements(result_id);

-- Before a newer attempt of the task has started, task.delivery.release can
-- instead approve that retained result. It first gives the task claim back to
-- the released attempt (owner decision c871db7f, option A). Each row authorizes
-- exactly one reacquisition: the released claim at record revision
-- claim_revision, which the reacquisition itself advances.
CREATE TABLE delivery_admission_reclaims (
    operation_id UUID PRIMARY KEY,
    hold_id UUID NOT NULL REFERENCES delivery_admission_holds,
    result_id UUID NOT NULL,
    attempt_id UUID NOT NULL REFERENCES execution_attempts(attempt_id),
    claim_revision BIGINT NOT NULL CHECK (claim_revision > 0),
    actor JSONB NOT NULL,
    recorded_at_ms BIGINT NOT NULL CHECK (recorded_at_ms > 0),
    UNIQUE (attempt_id, claim_revision)
);
CREATE TRIGGER delivery_admission_reclaims_immutable BEFORE UPDATE OR DELETE
 ON delivery_admission_reclaims FOR EACH ROW EXECUTE FUNCTION delivery_immutable();

-- 0251's guard, except that a released claim with a matching reclaim row can
-- be reacquired.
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
    AND NOT EXISTS(SELECT 1 FROM delivery_admission_reclaims r
      WHERE r.attempt_id=OLD.attempt_id AND r.claim_revision=OLD.record_revision)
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
UPDATE meta SET value='355' WHERE key='state_format_version';
