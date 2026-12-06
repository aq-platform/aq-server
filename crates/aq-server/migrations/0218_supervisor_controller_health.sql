-- Heartbeats prove liveness, not a successful controller/settings pass.
-- NULL supports old controllers: the manager also samples sustained errors
-- and backlog progress independently of these new reports.
ALTER TABLE supervisor_sessions
 ADD COLUMN last_controller_step_at_ms BIGINT,
 ADD COLUMN controller_error_since_ms BIGINT,
 ADD COLUMN controller_errors BIGINT NOT NULL DEFAULT 0;
UPDATE meta SET value='218' WHERE key='state_format_version';
