-- Long-running supervisors P11: the global supervisor's failure episode
-- (`supervisor.global_unavailable`) is a notification kind. Without it in the
-- check, opening the episode fails and the owner is never told.
ALTER TABLE notification_episodes DROP CONSTRAINT notification_episodes_kind_check;
ALTER TABLE notification_episodes ADD CONSTRAINT notification_episodes_kind_check CHECK(kind IN ('task.failed_or_blocked','decision.needed','question.asked','credential.invalid','milestone.gate_ready','worker.offline','storage.pressure','sandbox.preserved','session.stalled','supervisor.global_unavailable'));
UPDATE meta SET value='205' WHERE key='state_format_version';
