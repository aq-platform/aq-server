-- Capture registered build evidence when the attempt is offered. Do not
-- backfill: a node's current build cannot prove what a historical attempt ran.
SET LOCAL lock_timeout = '5s';
ALTER TABLE execution_attempts ADD COLUMN worker_build JSONB;
SET LOCAL lock_timeout TO DEFAULT;

CREATE FUNCTION capture_attempt_worker_build() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'INSERT' THEN
        SELECT jsonb_build_object(
            'worker_version', worker_version,
            'worker_commit', substring(worker_version FROM '\+([0-9a-f]{8,40})$')
        ) INTO NEW.worker_build FROM nodes WHERE id = NEW.node_id;
    ELSIF NEW.worker_build IS DISTINCT FROM OLD.worker_build THEN
        RAISE EXCEPTION 'attempt worker build is immutable';
    END IF;
    RETURN NEW;
END
$$;
CREATE TRIGGER attempt_worker_build_capture
    BEFORE INSERT OR UPDATE OF worker_build ON execution_attempts
    FOR EACH ROW EXECUTE FUNCTION capture_attempt_worker_build();

UPDATE meta SET value='342' WHERE key='state_format_version';
