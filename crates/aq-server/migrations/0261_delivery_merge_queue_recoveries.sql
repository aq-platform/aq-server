-- Recovery of an invalid merge-group commit for one approved result and PR.
-- Retained separately from the operation so later observers cannot redispatch.
CREATE TABLE delivery_merge_queue_recoveries (
    task_id UUID NOT NULL,
    result_head TEXT NOT NULL CHECK(result_head ~ '^[0-9a-f]{40}$'),
    target JSONB NOT NULL,
    pull_request BIGINT NOT NULL CHECK(pull_request > 0),
    state JSONB NOT NULL,
    deadline_ms BIGINT NOT NULL,
    PRIMARY KEY(task_id, result_head, target, pull_request)
);
UPDATE meta SET value='261' WHERE key='state_format_version';
