-- Task 353e5757: a result held on graph_version_conflict whose exact merge is
-- verified may be prepared once more at the task's current Graph version, by
-- the supervisor's audited recovery. Only that transition may replace the
-- frozen operation, expected version and payload: a new operation of a newer
-- version, never yet dispatched, recording the operation it supersedes.
SET LOCAL lock_timeout = '5s';
CREATE OR REPLACE FUNCTION profiled_auto_settlement_owner() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
 IF current_setting('aq.settlement_owner',true) IS DISTINCT FROM 'aq.settlement-owner.auto.1' THEN RAISE EXCEPTION 'automatic settlement owner required'; END IF;
 IF TG_OP='UPDATE' AND OLD.disposition='held' AND OLD.reason='graph_version_conflict'
   AND OLD.operation_id IS NOT NULL AND OLD.receipt IS NULL
   AND NEW.disposition='prepared' AND NEW.reason IS NULL AND NEW.receipt IS NULL
   AND NEW.dispatch_count=0 AND NEW.operation_id IS NOT NULL AND NEW.operation_id<>OLD.operation_id
   AND NEW.expected_version>OLD.expected_version
   AND NEW.expected_content_revision>=OLD.expected_content_revision
   AND NEW.payload_bytes IS NOT NULL
   AND NEW.graph_service IS NOT DISTINCT FROM OLD.graph_service
   AND ROW(NEW.report_id,NEW.attempt_id,NEW.created_at_ms,NEW.task_id,NEW.workspace_id)
       IS NOT DISTINCT FROM ROW(OLD.report_id,OLD.attempt_id,OLD.created_at_ms,OLD.task_id,OLD.workspace_id)
   AND NEW.evidence#>>'{version_recovery,superseded_operation_id}'=OLD.operation_id::text
   AND NEW.evidence#>>'{version_recovery,operation_id}' IS NOT NULL
 THEN RETURN NEW; END IF;
 IF TG_OP='UPDATE' AND (OLD.disposition IN ('confirmed','evidence_only')
   OR ROW(NEW.report_id,NEW.attempt_id,NEW.created_at_ms) IS DISTINCT FROM ROW(OLD.report_id,OLD.attempt_id,OLD.created_at_ms)
   OR (OLD.operation_id IS NOT NULL AND ROW(NEW.operation_id,NEW.expected_version,NEW.payload_bytes,NEW.graph_service) IS DISTINCT FROM ROW(OLD.operation_id,OLD.expected_version,OLD.payload_bytes,OLD.graph_service))
   OR NEW.dispatch_count < OLD.dispatch_count)
 THEN RAISE EXCEPTION 'immutable automatic settlement'; END IF;
 RETURN NEW;
END $$;

UPDATE meta SET value='346' WHERE key='state_format_version';
