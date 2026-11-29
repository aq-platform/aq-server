-- Additive: feature-off controllers continue using generation reports.
ALTER TABLE supervisor_controls ADD COLUMN session_id UUID NOT NULL DEFAULT gen_random_uuid();
CREATE TABLE supervisor_sessions (
 conversation_id UUID PRIMARY KEY REFERENCES supervisor_controls(conversation_id),
 instance_id UUID NOT NULL,
 phase TEXT NOT NULL CHECK(phase IN ('starting','running','restarting','stopping','stopped','crashlooping')),
 harness TEXT NOT NULL,
 provider TEXT NOT NULL,
 model TEXT NOT NULL,
 reasoning TEXT NOT NULL,
 cli_session_id TEXT NOT NULL,
 started_at_ms BIGINT NOT NULL,
 heartbeat_at_ms BIGINT NOT NULL,
 idle_since_ms BIGINT,
 restarts BIGINT NOT NULL DEFAULT 0,
 last_restart_reason TEXT,
 last_error TEXT,
 delivered_cursor BIGINT NOT NULL DEFAULT 0,
 inbox_cursor BIGINT NOT NULL DEFAULT 0,
 notes TEXT NOT NULL DEFAULT '',
 notes_at_ms BIGINT
);
CREATE TABLE supervisor_session_credentials (
 token_digest TEXT PRIMARY KEY,
 conversation_id UUID NOT NULL REFERENCES supervisor_sessions(conversation_id),
 instance_id UUID NOT NULL,
 issued_at_ms BIGINT NOT NULL,
 expires_at_ms BIGINT NOT NULL,
 revoked_at_ms BIGINT
);
CREATE INDEX supervisor_session_credentials_instance ON supervisor_session_credentials(conversation_id,instance_id);
UPDATE meta SET value='197' WHERE key='state_format_version';
