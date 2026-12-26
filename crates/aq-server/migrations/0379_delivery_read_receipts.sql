-- Task 89baa3bb. A delivery `work.read` answer is retained as its effect's
-- final row, whose receipt was bounded at 16384 bytes since 0158. Catalog
-- 2.6.0 and later answers carry the task's description (8192 bytes) and
-- acceptance criteria (8192), the result's conclusion (4096) and, from
-- 2.14.0, the failed checks' log (16384); the contract bounds the whole
-- answer at 65536 bytes. A task with long enough facts failed that check on
-- every read, so the host answered `outcome_unknown` on every delivery run
-- of it and delivery never decided on its result. A `work.read` receipt is
-- now bounded at 131072 bytes of jsonb text: the contract's 65536 bytes of
-- canonical JSON with room for jsonb's wider rendering.
SET LOCAL lock_timeout = '5s';
-- 0158 added the bound without a name, so it is found by its definition.
DO $$
DECLARE bound text;
BEGIN
    FOR bound IN
        SELECT conname FROM pg_constraint
        WHERE conrelid = 'playbook_effects'::regclass AND contype = 'c'
          AND pg_get_constraintdef(oid) LIKE '%octet_length((receipt)::text)%'
    LOOP
        EXECUTE format('ALTER TABLE playbook_effects DROP CONSTRAINT %I', bound);
    END LOOP;
END $$;
ALTER TABLE playbook_effects ADD CONSTRAINT playbook_effects_receipt_bound CHECK (
    octet_length(receipt::text) <= CASE
        WHEN status = 'plugin_completed' THEN 2097152
        WHEN command_name = 'work.read' THEN 131072
        ELSE 16384 END
);

-- The consecutive delivery runs whose `work.read` of the task failed at the
-- same host step with no known outcome, and the last such run. The second
-- one is refused with the step as its typed cause; a settled read clears it.
ALTER TABLE delivery_tasks
    ADD COLUMN read_failure_step TEXT CHECK (read_failure_step ~ '^[a-z][a-z_]{0,31}$'),
    ADD COLUMN read_failure_run TEXT CHECK (octet_length(read_failure_run) BETWEEN 1 AND 512),
    ADD COLUMN read_failure_runs INTEGER NOT NULL DEFAULT 0 CHECK (read_failure_runs BETWEEN 0 AND 1000000),
    ADD COLUMN read_failed_at_ms BIGINT,
    ADD CHECK ((read_failure_step IS NULL) = (read_failure_run IS NULL)
        AND (read_failure_step IS NULL) = (read_failed_at_ms IS NULL)
        AND (read_failure_step IS NULL) = (read_failure_runs = 0));
UPDATE meta SET value='379' WHERE key='state_format_version';
