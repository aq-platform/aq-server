ALTER TABLE task_workspace_sources
    ADD COLUMN request_id uuid NOT NULL DEFAULT gen_random_uuid() UNIQUE;

CREATE TABLE task_workspace_request_operations (
    attempt_id uuid NOT NULL REFERENCES execution_attempts(attempt_id) ON DELETE CASCADE,
    operation_id uuid PRIMARY KEY,
    request_digest text NOT NULL,
    http_status smallint NOT NULL CHECK (http_status BETWEEN 200 AND 599),
    response jsonb NOT NULL CHECK (jsonb_typeof(response) = 'object')
);
CREATE INDEX task_workspace_request_operations_attempt ON task_workspace_request_operations(attempt_id);

UPDATE meta SET value='283' WHERE key='state_format_version';
