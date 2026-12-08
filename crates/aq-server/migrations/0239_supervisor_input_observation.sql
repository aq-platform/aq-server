-- A bounded observation, committed only by successful supervisor input reads.
-- Admission audit records and delivery acknowledgements are not consumption.
ALTER TABLE supervisor_sessions ADD COLUMN input_consumed_at_ms BIGINT;
UPDATE meta SET value='239' WHERE key='state_format_version';
