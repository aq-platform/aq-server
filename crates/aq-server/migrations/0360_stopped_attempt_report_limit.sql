-- How long a stopped attempt's worker may take to report becomes the Setting
-- global.stall_limits.report_overdue_secs (default 1800, 0 for never), and a
-- slot reported with a hold code settles the attempt at once (`slot_held`).
SET LOCAL lock_timeout = '5s';
UPDATE stall_settings
SET value = value || '{"report_overdue_secs": 1800}'::jsonb
WHERE NOT value ? 'report_overdue_secs';
ALTER TABLE stopped_attempt_settlements DROP CONSTRAINT stopped_attempt_settlements_trigger_check;
ALTER TABLE stopped_attempt_settlements ADD CONSTRAINT stopped_attempt_settlements_trigger_check
 CHECK(trigger IN ('stop_recorded','slot_freed','slot_held','report_overdue','execution_deadline_expired','launch_refused'));
SET LOCAL lock_timeout TO DEFAULT;
UPDATE meta SET value='360' WHERE key='state_format_version';
