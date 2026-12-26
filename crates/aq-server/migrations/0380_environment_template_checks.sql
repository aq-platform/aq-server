-- The latest admitted-template check state each node reported for each
-- digest, next to `environment_ready` (POST /v1/worker/environments/ready,
-- optional `checks`). Each report replaces the node's rows: a digest it no
-- longer reports is deleted. `reports` counts the consecutive reports that
-- carried the same state, so a state that persists across reports shows in
-- worker.list (`template_checks`).
CREATE TABLE environment_template_checks (
    node_id UUID NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
    digest TEXT NOT NULL CHECK (digest ~ '^sha256:[0-9a-f]{64}$'),
    state TEXT NOT NULL CHECK (state IN ('pulled','absent','uncertain','failed')),
    error_category TEXT CHECK (error_category IN ('backend_failure','not_found','transport','other')),
    first_seen_ms BIGINT NOT NULL CHECK (first_seen_ms > 0),
    last_seen_ms BIGINT NOT NULL CHECK (last_seen_ms >= first_seen_ms),
    repeat_count BIGINT NOT NULL CHECK (repeat_count > 0),
    reports BIGINT NOT NULL DEFAULT 1 CHECK (reports > 0),
    reported_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (node_id, digest)
);
UPDATE meta SET value='379' WHERE key='state_format_version';
