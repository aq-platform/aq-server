-- Uncertain dashboard operations settle by observation, and an owner can
-- acknowledge one that cannot.
--
-- owner_availability keeps only the latest change, so an unknown
-- swarm.availability.set could never prove whether it applied once another
-- change replaced it. Every change is now also kept as a receipt row under the
-- operation that made it: a receipt proves the effect, and a generation past
-- the expected one without a receipt proves it can no longer apply.
CREATE TABLE owner_availability_changes (
 operation_id UUID NOT NULL,
 generation BIGINT NOT NULL CHECK (generation >= 2),
 available BOOLEAN NOT NULL,
 changed_at TIMESTAMPTZ NOT NULL,
 changed_by UUID NOT NULL REFERENCES users(id),
 PRIMARY KEY (operation_id, generation)
);
CREATE INDEX owner_availability_changes_generation ON owner_availability_changes(generation);
INSERT INTO owner_availability_changes(operation_id,generation,available,changed_at,changed_by)
 SELECT operation_id,generation,available,updated_at,updated_by FROM owner_availability;
CREATE FUNCTION record_owner_availability_change() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
 IF TG_OP='INSERT' OR ROW(NEW.generation,NEW.operation_id) IS DISTINCT FROM ROW(OLD.generation,OLD.operation_id) THEN
  INSERT INTO owner_availability_changes(operation_id,generation,available,changed_at,changed_by)
   VALUES(NEW.operation_id,NEW.generation,NEW.available,NEW.updated_at,NEW.updated_by);
 END IF;
 RETURN NEW;
END $$;
CREATE TRIGGER owner_availability_change_receipt AFTER INSERT OR UPDATE ON owner_availability
 FOR EACH ROW EXECUTE FUNCTION record_owner_availability_change();
CREATE FUNCTION guard_owner_availability_change() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
 RAISE EXCEPTION 'owner availability receipts are immutable';
END $$;
CREATE TRIGGER owner_availability_change_guard BEFORE UPDATE OR DELETE ON owner_availability_changes
 FOR EACH ROW EXECUTE FUNCTION guard_owner_availability_change();
CREATE TRIGGER owner_availability_change_truncate_guard BEFORE TRUNCATE ON owner_availability_changes
 FOR EACH STATEMENT EXECUTE FUNCTION guard_owner_availability_change();

-- An owner acknowledgement removes an uncertain operation from attention. It
-- records who and when, and never a disposition: the operation stays unknown.
ALTER TABLE dashboard_operations ADD COLUMN acknowledged_by UUID REFERENCES users(id);
ALTER TABLE dashboard_operations ADD COLUMN acknowledged_at TIMESTAMPTZ;
ALTER TABLE dashboard_operations ADD CONSTRAINT dashboard_operation_acknowledgement CHECK (
 (acknowledged_by IS NULL) = (acknowledged_at IS NULL)
 AND (acknowledged_at IS NULL OR acknowledged_at >= created_at)
);
CREATE OR REPLACE FUNCTION guard_dashboard_operation() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
 IF TG_OP IN ('DELETE','TRUNCATE') THEN RAISE EXCEPTION 'operation IDs cannot be removed'; END IF;
 IF ROW(NEW.operation_id,NEW.principal_id,NEW.kind,NEW.scope,NEW.request_digest,NEW.created_at)
 IS DISTINCT FROM ROW(OLD.operation_id,OLD.principal_id,OLD.kind,OLD.scope,OLD.request_digest,OLD.created_at) THEN
  RAISE EXCEPTION 'operation identity is immutable';
 END IF;
 IF OLD.retired_at IS NOT NULL AND NEW IS DISTINCT FROM OLD THEN RAISE EXCEPTION 'retired operation is immutable'; END IF;
 IF OLD.disposition IN ('confirmed','conflict','rejected') AND
   (NEW.disposition<>OLD.disposition OR NEW.updated_at<>OLD.updated_at OR (NEW.response IS DISTINCT FROM OLD.response AND NEW.retired_at IS NULL)) THEN
  RAISE EXCEPTION 'terminal receipt is immutable';
 END IF;
 IF NEW.updated_at<OLD.updated_at THEN RAISE EXCEPTION 'operation time cannot regress'; END IF;
 IF OLD.acknowledged_at IS NOT NULL AND
   ROW(NEW.acknowledged_by,NEW.acknowledged_at) IS DISTINCT FROM ROW(OLD.acknowledged_by,OLD.acknowledged_at) THEN
  RAISE EXCEPTION 'operation acknowledgement is immutable';
 END IF;
 IF OLD.acknowledged_at IS NULL AND NEW.acknowledged_at IS NOT NULL AND OLD.disposition NOT IN ('pending','unknown') THEN
  RAISE EXCEPTION 'only an uncertain operation can be acknowledged';
 END IF;
 RETURN NEW;
END $$;
UPDATE meta SET value='196' WHERE key='state_format_version';
