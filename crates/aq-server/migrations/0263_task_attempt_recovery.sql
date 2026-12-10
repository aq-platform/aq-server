-- A recovery check follows a specific attempt under the current project binding.
-- Scheduling and settlement still decide whether its claim can be released.
CREATE TABLE task_attempt_recovery (
    project_id UUID NOT NULL,
    project_revision BIGINT NOT NULL CHECK (project_revision > 0),
    task_id UUID NOT NULL,
    attempt_id UUID NOT NULL REFERENCES execution_attempts(attempt_id) ON DELETE CASCADE,
    retry_operation_id UUID REFERENCES owner_task_retry_intents(operation_id),
    blocker TEXT NOT NULL,
    owner TEXT NOT NULL,
    action TEXT NOT NULL,
    evidence_checked JSONB,
    last_checked_at_ms BIGINT,
    next_check_at_ms BIGINT,
    PRIMARY KEY (attempt_id, project_revision)
);
CREATE INDEX task_attempt_recovery_due ON task_attempt_recovery(next_check_at_ms, attempt_id)
    WHERE next_check_at_ms IS NOT NULL;
CREATE INDEX task_attempt_recovery_task ON task_attempt_recovery(project_id, task_id, project_revision)
    WHERE next_check_at_ms IS NOT NULL;
UPDATE meta SET value='263' WHERE key='state_format_version';
