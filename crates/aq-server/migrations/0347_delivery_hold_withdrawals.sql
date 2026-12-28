-- Permanent cancellation is separate from an exact-revision approval.
CREATE TABLE delivery_admission_withdrawals (
    operation_id UUID PRIMARY KEY,
    hold_id UUID NOT NULL UNIQUE REFERENCES delivery_admission_holds,
    reason TEXT NOT NULL CHECK (length(reason) BETWEEN 1 AND 2048),
    actor JSONB NOT NULL,
    recorded_at_ms BIGINT NOT NULL CHECK (recorded_at_ms > 0)
);
CREATE TRIGGER delivery_admission_withdrawals_immutable BEFORE UPDATE OR DELETE
 ON delivery_admission_withdrawals FOR EACH ROW EXECUTE FUNCTION delivery_immutable();
CREATE VIEW delivery_admission_active_holds AS
 SELECT h.* FROM delivery_admission_holds h
 WHERE NOT EXISTS (SELECT 1 FROM delivery_admission_withdrawals w WHERE w.hold_id=h.hold_id);
UPDATE meta SET value='347' WHERE key='state_format_version';
