-- The receipt is also the deadline. A replay or a second supervisor cannot
-- keep moving the same attempt's deadline. No timer or cleanup job is needed.
SET LOCAL lock_timeout = '5s';
CREATE TABLE task_hold_extensions (
    attempt_id UUID PRIMARY KEY,
    operation_id UUID NOT NULL UNIQUE,
    project_id UUID NOT NULL,
    task_id UUID NOT NULL,
    result_id UUID UNIQUE,
    actor JSONB NOT NULL,
    reason TEXT NOT NULL,
    next_action TEXT NOT NULL,
    recorded_at_ms BIGINT NOT NULL,
    expires_at_ms BIGINT NOT NULL CHECK (expires_at_ms > recorded_at_ms)
);
UPDATE meta SET value='310' WHERE key='state_format_version';
