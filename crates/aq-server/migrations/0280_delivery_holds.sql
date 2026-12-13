-- A supervisor can stop a task before it has a report or a forge publication.
-- Releases are immutable approvals of the exact report and, for a PR, its head.
CREATE TABLE delivery_admission_holds (
    hold_id UUID PRIMARY KEY,
    project_id UUID NOT NULL,
    task_id UUID NOT NULL,
    mode TEXT NOT NULL CHECK (mode IN ('publish', 'queue')),
    reason TEXT NOT NULL CHECK (length(reason) BETWEEN 1 AND 2048),
    release_condition TEXT NOT NULL CHECK (length(release_condition) BETWEEN 1 AND 512),
    owner JSONB NOT NULL,
    activation JSONB NOT NULL,
    recorded_at_ms BIGINT NOT NULL CHECK (recorded_at_ms > 0)
);
CREATE INDEX delivery_admission_holds_task ON delivery_admission_holds(project_id, task_id);
CREATE TABLE delivery_admission_releases (
    operation_id UUID PRIMARY KEY,
    hold_id UUID NOT NULL REFERENCES delivery_admission_holds,
    result_id UUID NOT NULL,
    pull_request BIGINT,
    published_head TEXT CHECK (published_head ~ '^[0-9a-f]{40}([0-9a-f]{24})?$'),
    evidence TEXT NOT NULL CHECK (length(evidence) BETWEEN 1 AND 2048),
    actor JSONB NOT NULL,
    recorded_at_ms BIGINT NOT NULL CHECK (recorded_at_ms > 0),
    CHECK ((pull_request IS NULL) = (published_head IS NULL))
);
CREATE INDEX delivery_admission_releases_subject
    ON delivery_admission_releases(hold_id, result_id, pull_request, published_head);
-- Commit before the forge write, so a lost response or a duplicate result-ready
-- run cannot spend the same approval a second time.
CREATE TABLE delivery_approved_merge_dispatches (
    project_id UUID NOT NULL,
    task_id UUID NOT NULL,
    result_id UUID NOT NULL,
    pull_request BIGINT NOT NULL,
    published_head TEXT NOT NULL,
    operation_id UUID NOT NULL,
    dispatched_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (project_id, task_id, result_id, pull_request, published_head)
);
UPDATE meta SET value='280' WHERE key='state_format_version';
