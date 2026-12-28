-- A custody observation belongs to a historical stop, and its indexed identity
-- must match the immutable report that is used as disposition evidence.
SET LOCAL lock_timeout = '5s';
ALTER TABLE stopped_source_custody
 ADD CONSTRAINT stopped_source_custody_stopped_attempt
   FOREIGN KEY (attempt_id) REFERENCES profiled_stopped_receipts(attempt_id),
 ADD CONSTRAINT stopped_source_custody_report_identity CHECK (
   report #>> '{binding,attempt_id}' IS NOT DISTINCT FROM attempt_id::TEXT
   AND report->>'operation_id' IS NOT DISTINCT FROM operation_id::TEXT
   AND report->>'boot_id' IS NOT DISTINCT FROM boot_id::TEXT
 );
SET LOCAL lock_timeout TO DEFAULT;
UPDATE meta SET value='341' WHERE key='state_format_version';
