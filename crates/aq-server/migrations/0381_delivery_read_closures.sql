-- Task 171e1ace. A delivery event run whose `work.read` ends without an
-- answer (refused by the host, or closed by recovery after it answered
-- `unknown`) is cancelled at that step. Each such run is counted here for the
-- result it was started for; the second consecutive one holds the result as
-- `delivery_read_failed`, so it has a delivery decision instead of a null one.
-- A read that answers clears the count.
SET LOCAL lock_timeout = '5s';
ALTER TABLE delivery_tasks
    ADD COLUMN read_closed_result_id UUID,
    ADD COLUMN read_closed_run TEXT CHECK (octet_length(read_closed_run) BETWEEN 1 AND 512),
    ADD COLUMN read_closed_runs INTEGER NOT NULL DEFAULT 0 CHECK (read_closed_runs BETWEEN 0 AND 1000000),
    ADD CHECK ((read_closed_result_id IS NULL) = (read_closed_run IS NULL)
        AND (read_closed_result_id IS NULL) = (read_closed_runs = 0));
UPDATE meta SET value='381' WHERE key='state_format_version';
