-- Owner-required supervisor escalations (`supervisor.owner_escalation`) are a
-- notification kind: one episode per exact decision revision.
ALTER TABLE notification_episodes DROP CONSTRAINT notification_episodes_kind_check;
ALTER TABLE notification_episodes ADD CONSTRAINT notification_episodes_kind_check CHECK(kind IN ('task.failed_or_blocked','decision.needed','question.asked','credential.invalid','milestone.gate_ready','worker.offline','storage.pressure','sandbox.preserved','session.stalled','supervisor.global_unavailable','supervisor.owner_escalation'));
UPDATE meta SET value='221' WHERE key='state_format_version';
