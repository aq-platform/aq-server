-- P7: all checks on the default branch, including optional checks.
-- One row per head, refreshed as queued checks complete. Preserve the first
-- red observation separately from the latest read's timestamp.
CREATE TABLE default_branch_checks (
    project_id UUID NOT NULL,
    head TEXT NOT NULL,
    observed_at_ms BIGINT NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('green', 'red', 'pending')),
    failing JSONB NOT NULL,
    merged_by_task UUID,
    red_since_ms BIGINT,
    PRIMARY KEY (project_id, head)
);
CREATE INDEX default_branch_checks_latest ON default_branch_checks(project_id, observed_at_ms DESC);
UPDATE meta SET value='203' WHERE key='state_format_version';
