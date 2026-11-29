-- An owner's retry of a task whose offer was refused `startup_over_limit`
-- (its startup text is over the execution profile's or the startup ceiling
-- Setting's limit) overrides the refusal, as it overrides the other limit
-- holds: the task is offered again with the startup text bounded only by what
-- a renderer delivers (1 MiB). One row per task, kept for the task's life;
-- a later retry replaces the owner's reason. The refusal row is removed in the
-- same transaction.
-- Additive: a new table; no row is touched, so an older server keeps running
-- on the migrated schema.
SET LOCAL lock_timeout = '5s';
CREATE TABLE task_startup_overrides (
    task_id UUID PRIMARY KEY,
    operation_id UUID NOT NULL,
    reason TEXT NOT NULL CHECK (length(reason) BETWEEN 1 AND 1024),
    actor TEXT NOT NULL CHECK (length(actor) BETWEEN 1 AND 320),
    recorded_at_ms BIGINT NOT NULL CHECK (recorded_at_ms > 0)
);
SET LOCAL lock_timeout TO DEFAULT;
UPDATE meta SET value='206' WHERE key='state_format_version';
