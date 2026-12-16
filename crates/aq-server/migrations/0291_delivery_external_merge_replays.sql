-- An accepted external merge can enqueue one result-ready announcement.
-- Keep mutable dispatch bookkeeping separate from the immutable receipt.
SET LOCAL lock_timeout = '5s';

CREATE TABLE delivery_external_merge_replays (
    operation_id uuid PRIMARY KEY REFERENCES delivery_external_merges(operation_id),
    queued_at_ms bigint NOT NULL,
    event_id uuid UNIQUE
);
CREATE INDEX delivery_external_merge_replays_pending
    ON delivery_external_merge_replays(queued_at_ms, operation_id) WHERE event_id IS NULL;

SET LOCAL lock_timeout TO DEFAULT;
UPDATE meta SET value='291' WHERE key='state_format_version';
