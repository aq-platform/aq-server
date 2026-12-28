-- Preserve the hold and merge that superseded it, independently of the live decision.
CREATE TABLE delivery_merge_resolutions (
    result_id uuid PRIMARY KEY REFERENCES profiled_result_reports(report_id),
    original_hold jsonb,
    original_task_hold jsonb,
    merge_evidence jsonb NOT NULL,
    reason text NOT NULL,
    resolved_at_ms bigint NOT NULL
);
CREATE TRIGGER delivery_merge_resolution_immutable BEFORE UPDATE OR DELETE ON delivery_merge_resolutions
    FOR EACH ROW EXECUTE FUNCTION delivery_immutable();
CREATE TABLE delivery_verified_settlements (
    operation_id uuid PRIMARY KEY,
    attempt_id uuid NOT NULL REFERENCES execution_attempts(attempt_id),
    report_id uuid NOT NULL REFERENCES profiled_result_reports(report_id),
    owner_id uuid NOT NULL REFERENCES users(id),
    receipt jsonb NOT NULL
);
CREATE TRIGGER delivery_verified_settlement_immutable BEFORE UPDATE OR DELETE ON delivery_verified_settlements
    FOR EACH ROW EXECUTE FUNCTION delivery_immutable();
UPDATE meta SET value='298' WHERE key='state_format_version';
