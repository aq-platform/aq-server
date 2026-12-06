-- External delivery of a Git-granted result (result.delivery.ancestry): the
-- owner's or project supervisor's receipt that the exact retained result head
-- is in the ancestry of a CI-attested synced main, verified by AQ. One delivery
-- per result; the operation ID names the observation that recorded it.
SET LOCAL lock_timeout = '5s';
CREATE TABLE delivery_ancestry_receipts (
 report_id uuid PRIMARY KEY REFERENCES profiled_result_reports(report_id),
 operation_id uuid NOT NULL UNIQUE,
 task_id uuid NOT NULL,
 attempt_id uuid NOT NULL,
 repository_id uuid NOT NULL,
 original_head text NOT NULL CHECK (original_head ~ '^[0-9a-f]{40}$'),
 published_head text NOT NULL CHECK (published_head ~ '^[0-9a-f]{40}$'),
 evidence jsonb NOT NULL CHECK (octet_length(evidence::text) <= 16384),
 recorded_at_ms bigint NOT NULL CHECK (recorded_at_ms > 0)
);
CREATE INDEX delivery_ancestry_receipts_task ON delivery_ancestry_receipts(task_id);
CREATE TRIGGER delivery_ancestry_receipt_immutable BEFORE UPDATE OR DELETE ON delivery_ancestry_receipts
 FOR EACH ROW EXECUTE FUNCTION delivery_immutable();
SET LOCAL lock_timeout TO DEFAULT;
UPDATE meta SET value='225' WHERE key='state_format_version';
