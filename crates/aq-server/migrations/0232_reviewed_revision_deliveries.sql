-- An accepted correction is evidence about an integrated revision. Original
-- report, publication and exact-merge receipts retain their own identities.
SET LOCAL lock_timeout = '5s';
CREATE TABLE reviewed_revision_deliveries (
    report_id uuid PRIMARY KEY REFERENCES profiled_result_reports(report_id),
    operation_id uuid NOT NULL UNIQUE,
    task_id uuid NOT NULL,
    repository_id uuid NOT NULL,
    binding_generation bigint NOT NULL CHECK (binding_generation > 0),
    merge_sha text NOT NULL CHECK (merge_sha ~ '^[0-9a-f]{40}$'),
    receipt jsonb NOT NULL CHECK (octet_length(receipt::text) <= 65536)
);
CREATE INDEX reviewed_revision_delivery_task ON reviewed_revision_deliveries(task_id,repository_id,binding_generation);
CREATE TRIGGER reviewed_revision_delivery_immutable BEFORE UPDATE OR DELETE ON reviewed_revision_deliveries
    FOR EACH ROW EXECUTE FUNCTION delivery_immutable();
CREATE TRIGGER reviewed_revision_delivery_no_truncate BEFORE TRUNCATE ON reviewed_revision_deliveries
    FOR EACH STATEMENT EXECUTE FUNCTION delivery_immutable();
SET LOCAL lock_timeout TO DEFAULT;
UPDATE meta SET value='232' WHERE key='state_format_version';
