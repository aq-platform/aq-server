-- Accepted local results (no Git grant) whose publish found the destination
-- held by another publication. Nothing was sent for them; the server resumes
-- each through the ordinary acceptance, ownership and compare-and-set path
-- once the destination is released, and after a restart.
CREATE TABLE profiled_publication_waiters (
    report_id uuid PRIMARY KEY REFERENCES profiled_result_reports(report_id),
    attempt_id uuid NOT NULL REFERENCES execution_attempts(attempt_id),
    repository_id uuid NOT NULL,
    -- The canonical destination key, as delivery_destinations stores it.
    target text NOT NULL CHECK (octet_length(target) BETWEEN 1 AND 1024),
    -- The publish operation that held the destination when last observed.
    blocking_operation_id uuid,
    waiting_since_ms bigint NOT NULL CHECK (waiting_since_ms > 0),
    observed_at_ms bigint NOT NULL CHECK (observed_at_ms > 0),
    -- The earliest reconciliation of this waiter; 0 once its destination is released.
    next_check_ms bigint NOT NULL CHECK (next_check_ms >= 0),
    wakes integer NOT NULL DEFAULT 0 CHECK (wakes >= 0)
);
CREATE INDEX profiled_publication_waiters_blocking
    ON profiled_publication_waiters(blocking_operation_id) WHERE blocking_operation_id IS NOT NULL;
CREATE INDEX profiled_publication_waiters_due ON profiled_publication_waiters(next_check_ms);

-- The release of the operation a waiter was blocked by makes it due at once,
-- in the same transaction. (A waiter's own publication never wakes it.)
CREATE FUNCTION wake_publication_waiters() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    UPDATE profiled_publication_waiters SET next_check_ms=0
        WHERE blocking_operation_id=OLD.operation_id;
    RETURN NULL;
END;
$$;
CREATE TRIGGER publication_destination_released AFTER DELETE ON delivery_destinations
    FOR EACH ROW EXECUTE FUNCTION wake_publication_waiters();

UPDATE meta SET value='238' WHERE key='state_format_version';
