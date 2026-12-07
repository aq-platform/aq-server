ALTER TABLE worker_diagnostic_receivers ADD COLUMN held_slot_boot_id uuid;

-- Held-slot replies use a dedicated typed path. Legacy owner checks cannot
-- dispatch or write these operations.
CREATE TABLE held_slot_diagnostics (
    operation_id uuid PRIMARY KEY,
    actor_id uuid NOT NULL,
    project_id uuid,
    node_id uuid NOT NULL REFERENCES nodes(id),
    target jsonb NOT NULL,
    receiver_boot_id uuid,
    hold_since_ms bigint,
    requested_at_ms bigint NOT NULL,
    expires_at_ms bigint NOT NULL,
    dispatched_at_ms bigint,
    unavailable_reason text,
    result jsonb,
    received_at_ms bigint,
    CHECK (unavailable_reason IS NOT NULL OR
           (receiver_boot_id IS NOT NULL AND hold_since_ms IS NOT NULL AND project_id IS NOT NULL)),
    CHECK ((result IS NULL) = (received_at_ms IS NULL)),
    CHECK (result IS NULL OR (dispatched_at_ms IS NOT NULL AND unavailable_reason IS NULL))
);
CREATE UNIQUE INDEX held_slot_diagnostics_active ON held_slot_diagnostics(node_id)
    WHERE unavailable_reason IS NULL AND result IS NULL;

UPDATE meta SET value='235' WHERE key='state_format_version';
