-- Evidence-only publication is terminal for the result, without a Graph
-- completion receipt or task release. The original report and source remain.
SET LOCAL lock_timeout = '5s';
ALTER TABLE profiled_auto_settlements
    DROP CONSTRAINT profiled_auto_settlements_disposition_check;
ALTER TABLE profiled_auto_settlements ADD CHECK (
    disposition IN ('held','rework_required','prepared','possible','confirmed','evidence_only')
);
ALTER TABLE profiled_auto_settlements ADD CHECK (
    disposition <> 'evidence_only' OR
    (operation_id IS NULL AND receipt IS NULL AND dispatch_count=0)
);
ALTER TABLE delivery_decisions DROP CONSTRAINT delivery_decisions_decision_check;
ALTER TABLE delivery_decisions ADD CHECK (
    decision IN ('completed','returned','held','evidence_only')
);
-- A settled evidence-only result is immutable, just like confirmed completion.
CREATE OR REPLACE FUNCTION profiled_auto_settlement_owner() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
 IF current_setting('aq.settlement_owner',true) IS DISTINCT FROM 'aq.settlement-owner.auto.1' THEN RAISE EXCEPTION 'automatic settlement owner required'; END IF;
 IF TG_OP='UPDATE' AND (OLD.disposition IN ('confirmed','evidence_only')
   OR ROW(NEW.report_id,NEW.attempt_id,NEW.created_at_ms) IS DISTINCT FROM ROW(OLD.report_id,OLD.attempt_id,OLD.created_at_ms)
   OR (OLD.operation_id IS NOT NULL AND ROW(NEW.operation_id,NEW.expected_version,NEW.payload_bytes,NEW.graph_service) IS DISTINCT FROM ROW(OLD.operation_id,OLD.expected_version,OLD.payload_bytes,OLD.graph_service))
   OR NEW.dispatch_count < OLD.dispatch_count)
 THEN RAISE EXCEPTION 'immutable automatic settlement'; END IF;
 RETURN NEW;
END $$;

UPDATE meta SET value='283' WHERE key='state_format_version';
