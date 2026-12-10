-- Settings commands, increment 4 (docs/design/settings-commands.md §3.2):
-- the routing switch gets the revision fence and author it lacked, and both
-- its sets and the playbook source document edits keep a receipt under their
-- operation ID, so a retried set is answered with the first receipt.
ALTER TABLE routing_state
    ADD COLUMN revision BIGINT NOT NULL DEFAULT 1 CHECK (revision >= 1),
    -- The approving owner of the last fenced set; NULL for a legacy `routing.set`.
    ADD COLUMN updated_by UUID,
    ADD COLUMN updated_at_ms BIGINT;
-- Rolling (architecture 0006): each insert keeps the newest 4096.
CREATE TABLE routing_state_operations (
    operation_id UUID PRIMARY KEY,
    actor_id UUID NOT NULL,
    request_digest TEXT NOT NULL,
    receipt JSONB NOT NULL CHECK (jsonb_typeof(receipt) = 'object'),
    created_at_ms BIGINT NOT NULL
);
CREATE INDEX routing_state_operations_created ON routing_state_operations(created_at_ms);
-- Rolling as above: the revision each `PUT …/markdown` with an operation ID saved.
CREATE TABLE playbook_source_operations (
    operation_id UUID PRIMARY KEY,
    source_id TEXT NOT NULL,
    request_digest TEXT NOT NULL,
    revision BIGINT NOT NULL CHECK (revision >= 0),
    created_at_ms BIGINT NOT NULL
);
CREATE INDEX playbook_source_operations_created ON playbook_source_operations(created_at_ms);
UPDATE meta SET value='255' WHERE key='state_format_version';
