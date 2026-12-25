-- The global supervisor may record integrated checks, an external delivery or
-- a verified merge for a task workspace result. The evidence row names the
-- owner the supervisor acts for; this row says the supervisor recorded it.
CREATE TABLE task_workspace_supervisor_attestations (
    operation_id uuid PRIMARY KEY,
    supervisor_id uuid NOT NULL,
    recorded_at_ms bigint NOT NULL CHECK (recorded_at_ms > 0)
);

UPDATE meta SET value='364' WHERE key='state_format_version';
