-- The task execution read asks for the latest event of any kind. The partial
-- performance_observation_task_window index cannot serve that unfiltered read.
SET LOCAL lock_timeout = '5s';
CREATE INDEX observation_attempt_last_event ON observation_events(attempt_id, recorded_at_ms DESC);
UPDATE meta SET value='213' WHERE key='state_format_version';
