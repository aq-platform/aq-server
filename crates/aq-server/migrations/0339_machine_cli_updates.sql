-- Machine-scoped bundle requests and their durable audit receipts.
CREATE TABLE machine_cli_updates (
    operation_id UUID PRIMARY KEY,
    request_seq BIGINT GENERATED ALWAYS AS IDENTITY,
    machine_key TEXT NOT NULL,
    cli TEXT NOT NULL,
    version TEXT NOT NULL,
    bundle_digest TEXT NOT NULL,
    requested_by UUID NOT NULL REFERENCES users(id),
    requested_at_ms BIGINT NOT NULL,
    completed_at_ms BIGINT
);
CREATE INDEX machine_cli_updates_latest ON machine_cli_updates(machine_key, cli, request_seq DESC);
UPDATE meta SET value='339' WHERE key='state_format_version';
