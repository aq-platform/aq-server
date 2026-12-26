-- A session still at work when its execution deadline expired was cut off with
-- no warning and no result report (task 40cab3fa, attempt fdf607b4): the stall
-- ladder only nudges a session without progress, and the stopped-attempt
-- settlement recorded the run as one more `execution_deadline_expired` with no
-- report. Its replacement had only the pushed branch.
--
-- `deadline_notice_secs` (Setting `global.stall_limits`, 0 for never) is how
-- long before its execution deadline the server mails a live session a notice
-- to push and report (`profiled_execution::deadline_report`). Each notice is
-- recorded once per attempt and deadline.
--
-- A stopped attempt with no result whose stop came at or after its execution
-- deadline settles with the typed outcome `deadline_expired`: the task branch
-- head the server retained, the notice and its delivery, and the run's last
-- progress evidence. The server posts it on the task thread, which the
-- replacement's startup text carries, and the health check "run ended with no
-- result report" does not count such an attempt.
SET LOCAL lock_timeout = '5s';
UPDATE stall_settings
SET value = value || '{"deadline_notice_secs": 900}'::jsonb
WHERE NOT value ? 'deadline_notice_secs';
CREATE TABLE execution_deadline_notices (
 attempt_id UUID NOT NULL REFERENCES execution_attempts(attempt_id),
 deadline_ms BIGINT NOT NULL CHECK(deadline_ms>0),
 message_id UUID NOT NULL UNIQUE,
 lead_ms BIGINT NOT NULL CHECK(lead_ms>0),
 sent_at_ms BIGINT NOT NULL CHECK(sent_at_ms>0 AND sent_at_ms<deadline_ms),
 PRIMARY KEY(attempt_id,deadline_ms)
);
CREATE TABLE deadline_expired_settlements (
 attempt_id UUID PRIMARY KEY REFERENCES execution_attempts(attempt_id),
 task_id UUID NOT NULL,
 deadline_ms BIGINT NOT NULL CHECK(deadline_ms>0),
 stopped_at_ms BIGINT CHECK(stopped_at_ms>0),
 source_disposition TEXT NOT NULL CHECK(octet_length(source_disposition) BETWEEN 1 AND 64),
 report JSONB NOT NULL
  CHECK(jsonb_typeof(report)='object' AND report->>'outcome'='deadline_expired'
    AND octet_length(report::TEXT)<=16384),
 comment_id UUID,
 recorded_at_ms BIGINT NOT NULL CHECK(recorded_at_ms>0),
 updated_at_ms BIGINT NOT NULL CHECK(updated_at_ms>=recorded_at_ms)
);
CREATE INDEX deadline_expired_settlements_task ON deadline_expired_settlements(task_id);
SET LOCAL lock_timeout TO DEFAULT;
UPDATE meta SET value='385' WHERE key='state_format_version';
