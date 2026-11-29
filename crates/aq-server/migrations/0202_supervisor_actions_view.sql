-- Additive: feature-off supervisors continue using the per-turn control path.
CREATE VIEW supervisor_actions AS
 SELECT c.conversation_id, a.*
 FROM command_audit a JOIN supervisor_controls c ON c.actor_id=a.caller_id
 WHERE a.caller_kind='supervisor';
ALTER TABLE supervisor_controls ADD COLUMN restart_request JSONB;
-- The controller publishes a bounded snapshot; inspect never needs host access.
ALTER TABLE supervisor_sessions ADD COLUMN terminal_tail TEXT NOT NULL DEFAULT '';
ALTER TABLE supervisor_sessions ADD COLUMN terminal_at_ms BIGINT;
UPDATE meta SET value='202' WHERE key='state_format_version';
