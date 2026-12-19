-- Task a7c3e1d2: a stopped attempt whose receipt recovery was refused with
-- digest_mismatch holds its task until a supervisor can see why and record a
-- verified source disposition.
SET LOCAL lock_timeout = '5s';

-- Both sides of the latest receipt-inventory-v2 digest_mismatch for an
-- attempt on its node: the central digests and the worker's sealed ones.
-- Evidence only. It never stands in for a central receipt.
CREATE TABLE receipt_inventory_mismatches (
    attempt_id UUID NOT NULL REFERENCES execution_attempts(attempt_id),
    node_id UUID NOT NULL,
    boot_id UUID NOT NULL,
    generation BIGINT NOT NULL CHECK (generation > 0),
    evidence JSONB NOT NULL CHECK (jsonb_typeof(evidence) = 'object'),
    first_seen_at_ms BIGINT NOT NULL,
    recorded_at_ms BIGINT NOT NULL CHECK (recorded_at_ms >= first_seen_at_ms),
    PRIMARY KEY (attempt_id, node_id)
);

-- The audit record of attempt.source_handoff.dispose. One per attempt; the
-- operation ID replays the same receipt.
CREATE TABLE source_handoff_dispositions (
    attempt_id UUID PRIMARY KEY REFERENCES execution_attempts(attempt_id),
    operation_id UUID NOT NULL UNIQUE,
    task_id UUID NOT NULL,
    report_id UUID NOT NULL,
    recovery_operation_id UUID NOT NULL,
    actor_id UUID NOT NULL,
    disposition TEXT NOT NULL CHECK (disposition IN ('no_changes', 'retained_source')),
    reason TEXT NOT NULL CHECK (length(reason) BETWEEN 1 AND 4096),
    receipt JSONB NOT NULL CHECK (jsonb_typeof(receipt) = 'object'),
    recorded_at_ms BIGINT NOT NULL
);

SET LOCAL lock_timeout TO DEFAULT;
UPDATE meta SET value='315' WHERE key='state_format_version';
