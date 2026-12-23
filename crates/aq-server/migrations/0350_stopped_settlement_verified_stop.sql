-- Reconcile a verified stop even while the worker retains its slot for source
-- recovery. Missing source stays protected with a typed supported next action.
SET LOCAL lock_timeout = '5s';
ALTER TABLE stopped_attempt_settlements DROP CONSTRAINT stopped_attempt_settlements_trigger_check;
ALTER TABLE stopped_attempt_settlements ADD CONSTRAINT stopped_attempt_settlements_trigger_check
 CHECK(trigger IN ('stop_recorded','slot_freed','report_overdue','execution_deadline_expired','launch_refused'));
SET LOCAL lock_timeout TO DEFAULT;
UPDATE meta SET value='350' WHERE key='state_format_version';
