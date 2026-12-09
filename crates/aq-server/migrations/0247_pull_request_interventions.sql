-- Owner and global supervisor pull request interventions (`pull_request.close`,
-- `pull_request.dequeue`): one receipt per operation ID, the reason given, the
-- forge's answer and the AQ tasks whose delivery the pull request backed.
-- Additive: an older server never reads or writes it.
CREATE TABLE pull_request_interventions (
    operation_id UUID PRIMARY KEY,
    action TEXT NOT NULL CHECK(action IN ('close','dequeue')),
    project_id UUID NOT NULL,
    repository TEXT NOT NULL CHECK(length(repository) BETWEEN 3 AND 256),
    number BIGINT NOT NULL CHECK(number BETWEEN 1 AND 1000000000),
    reason TEXT NOT NULL CHECK(length(reason) BETWEEN 1 AND 2048),
    caller_kind TEXT NOT NULL CHECK(caller_kind IN ('owner','supervisor')),
    caller_id UUID NOT NULL,
    payload_digest TEXT NOT NULL CHECK(length(payload_digest) = 64),
    task_ids UUID[] NOT NULL DEFAULT '{}',
    response JSONB NOT NULL CHECK(jsonb_typeof(response) = 'object'),
    recorded_at_ms BIGINT NOT NULL CHECK(recorded_at_ms > 0)
);
CREATE INDEX pull_request_interventions_tasks ON pull_request_interventions USING GIN(task_ids);
UPDATE meta SET value='247' WHERE key='state_format_version';
