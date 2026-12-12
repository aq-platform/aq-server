CREATE TABLE node_harness_bundles (
    node_id UUID PRIMARY KEY REFERENCES nodes(id) ON DELETE CASCADE,
    reported_at_ms BIGINT NOT NULL,
    harnesses JSONB NOT NULL CHECK (jsonb_typeof(harnesses) = 'array')
);
UPDATE meta SET value='279' WHERE key='state_format_version';
