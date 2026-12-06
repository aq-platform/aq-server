-- `server.restart` and `server.deploy`: one row per request, kept as the audit
-- log of the two commands: who asked, why, through which route and how it
-- ended. A refused request is a row too (state 'refused', with the typed
-- error); a later request with the same operation id replaces it. The partial
-- unique index is the concurrency guard: at most one operation has no outcome
-- yet, whatever races to write it.
-- Additive: a new table.
SET LOCAL lock_timeout = '5s';
CREATE TABLE server_operations (
    operation_id UUID PRIMARY KEY,
    kind TEXT NOT NULL CHECK (kind IN ('restart', 'deploy')),
    commit_sha TEXT CHECK (commit_sha ~ '^[0-9a-f]{40}$'),
    previous_commit TEXT CHECK (previous_commit ~ '^[0-9a-f]{40}$'),
    reason TEXT NOT NULL,
    requested_by UUID NOT NULL,
    requested_via TEXT NOT NULL CHECK (requested_via IN ('owner', 'supervisor')),
    requested_at_ms BIGINT NOT NULL,
    deadline_ms BIGINT NOT NULL,
    boot_id UUID NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('requested', 'succeeded', 'failed', 'rolled_back', 'timed_out', 'refused')),
    error_code TEXT,
    detail TEXT NOT NULL DEFAULT '',
    finished_at_ms BIGINT,
    settled_boot_id UUID,
    CHECK (state = 'refused' OR (kind = 'deploy') = (commit_sha IS NOT NULL)),
    CHECK ((state IN ('requested', 'succeeded')) = (error_code IS NULL))
);
CREATE UNIQUE INDEX server_operations_one_open ON server_operations ((TRUE)) WHERE state = 'requested';
CREATE INDEX server_operations_recent ON server_operations (requested_at_ms DESC);
UPDATE meta SET value='215' WHERE key='state_format_version';
