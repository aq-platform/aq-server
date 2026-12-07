-- Exact-main receipts for no-grant results. The original publication record
-- remains history. A new main can be proved under a new operation ID.
CREATE TABLE profiled_delivery_landings (
 operation_id uuid PRIMARY KEY,
 report_id uuid NOT NULL REFERENCES profiled_result_reports(report_id),
 attempt_id uuid NOT NULL REFERENCES execution_attempts(attempt_id),
 source_operation_id uuid NOT NULL,
 original_head text NOT NULL CHECK (original_head ~ '^[0-9a-f]{40}$'),
 published_head text NOT NULL CHECK (published_head ~ '^[0-9a-f]{40}$'),
 evidence jsonb NOT NULL CHECK (octet_length(evidence::text) <= 32768),
 recorded_at_ms bigint NOT NULL CHECK (recorded_at_ms > 0)
);
CREATE INDEX profiled_delivery_landings_report ON profiled_delivery_landings(report_id, published_head);
CREATE TRIGGER profiled_delivery_landing_immutable BEFORE UPDATE OR DELETE ON profiled_delivery_landings
 FOR EACH ROW EXECUTE FUNCTION delivery_immutable();

UPDATE meta SET value='235' WHERE key='state_format_version';
