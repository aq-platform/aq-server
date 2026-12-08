-- Keep recovery jobs outside the read-only diagnosis queue. A rolling downgrade
-- must never dispatch a recovery operation as a diagnosis or general host check.
SET LOCAL lock_timeout = '5s';
CREATE TABLE worker_receipt_recoveries (
    operation_id uuid PRIMARY KEY,
    actor_id uuid NOT NULL,
    project_id uuid NOT NULL,
    node_id uuid NOT NULL REFERENCES nodes(id),
    target jsonb NOT NULL,
    reason text NOT NULL CHECK (char_length(reason) BETWEEN 1 AND 512),
    receiver_boot_id uuid,
    hold_since_ms bigint,
    requested_at_ms bigint NOT NULL,
    expires_at_ms bigint NOT NULL CHECK (expires_at_ms > requested_at_ms),
    dispatched_at_ms bigint,
    receiver_id text CHECK (receiver_id IN ('hosted', 'local_diagnosis')),
    unavailable_reason text,
    result jsonb CHECK (octet_length(result::text) <= 4096),
    received_at_ms bigint,
    CHECK (receiver_boot_id IS NOT NULL OR unavailable_reason IS NOT NULL),
    CHECK ((dispatched_at_ms IS NULL) = (receiver_id IS NULL)),
    CHECK ((received_at_ms IS NULL) = (result IS NULL)),
    CHECK (result IS NULL OR (receiver_id IS NOT NULL AND unavailable_reason IS NULL))
);
CREATE UNIQUE INDEX worker_receipt_recoveries_active ON worker_receipt_recoveries(node_id)
    WHERE unavailable_reason IS NULL AND result IS NULL;
UPDATE meta SET value='254' WHERE key='state_format_version';
