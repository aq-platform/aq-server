-- A stopped attempt whose execution deadline has passed is due for server
-- settlement whatever its slot report says (task 0643291e): no grant lets its
-- worker run, push or report any more. Before, without a fresh slot report or
-- a readable stop time, it stayed effects `unknown` and retention `pending`.
SET LOCAL lock_timeout = '5s';
ALTER TABLE stopped_attempt_settlements DROP CONSTRAINT stopped_attempt_settlements_trigger_check;
ALTER TABLE stopped_attempt_settlements ADD CONSTRAINT stopped_attempt_settlements_trigger_check
 CHECK(trigger IN ('slot_freed','report_overdue','execution_deadline_expired','launch_refused'));
SET LOCAL lock_timeout TO DEFAULT;
UPDATE meta SET value='345' WHERE key='state_format_version';
