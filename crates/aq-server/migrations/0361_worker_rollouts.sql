CREATE TABLE worker_rollouts (
    operation_id UUID PRIMARY KEY,
    revision TEXT NOT NULL CHECK (revision ~ '^[0-9a-f]{40}$'),
    canary_node_id UUID NOT NULL,
    reason TEXT NOT NULL,
    requested_by UUID NOT NULL,
    requested_via TEXT NOT NULL CHECK (requested_via IN ('owner', 'supervisor')),
    requested_at_ms BIGINT NOT NULL,
    step_timeout_ms BIGINT NOT NULL CHECK (step_timeout_ms > 0),
    verify_by_ms BIGINT,
    state TEXT NOT NULL CHECK (state IN ('canary', 'verifying', 'fleet', 'rolling_back', 'succeeded', 'rolled_back', 'rollback_failed', 'failed')),
    targets JSONB NOT NULL,
    proof JSONB,
    error TEXT,
    finished_at_ms BIGINT,
    CHECK ((finished_at_ms IS NULL) = (state IN ('canary', 'verifying', 'fleet', 'rolling_back')))
);
CREATE UNIQUE INDEX worker_rollouts_one_open ON worker_rollouts ((TRUE)) WHERE finished_at_ms IS NULL;

<<<<<<<< HEAD:crates/aq-server/migrations/0349_worker_rollouts.sql
UPDATE meta SET value='349' WHERE key='state_format_version';
========
UPDATE meta SET value='361' WHERE key='state_format_version';
>>>>>>>> refs/remotes/central/main:crates/aq-server/migrations/0361_worker_rollouts.sql
