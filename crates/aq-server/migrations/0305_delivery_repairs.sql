CREATE TABLE delivery_repairs (
    repair_task UUID PRIMARY KEY,
    original_task UUID NOT NULL,
    original_result UUID NOT NULL,
    project_id UUID NOT NULL,
    repository_id UUID NOT NULL,
    repository_generation BIGINT NOT NULL,
    pull_request BIGINT NOT NULL CHECK (pull_request > 0),
    failing_head TEXT NOT NULL CHECK (failing_head ~ '^[0-9a-f]{40}$'),
    failure JSONB NOT NULL,
    graph_request JSONB NOT NULL,
    created_at_ms BIGINT NOT NULL,
    linked BOOLEAN NOT NULL DEFAULT FALSE,
    repair_result UUID UNIQUE,
    published_head TEXT CHECK (published_head ~ '^[0-9a-f]{40}$'),
    finished BOOLEAN NOT NULL DEFAULT FALSE,
    failure_on_repair JSONB,
    escalated BOOLEAN NOT NULL DEFAULT FALSE,
    checked_at_ms BIGINT NOT NULL DEFAULT 0,
    UNIQUE (repository_id, pull_request, failing_head)
);
CREATE INDEX delivery_repairs_original_result ON delivery_repairs(original_result);

-- A repair advances the central branch as well as the forge branch. Later
-- forge-only refreshes must keep using the central repair head for cleanup.
ALTER TABLE delivery_branch_refreshes ADD COLUMN repair_head TEXT
    CHECK (repair_head ~ '^[0-9a-f]{40}$');
ALTER TABLE delivery_pull_requests ADD COLUMN repair_checked_at_ms BIGINT NOT NULL DEFAULT 0;

UPDATE meta SET value='305' WHERE key='state_format_version';
