-- Long-running supervisors P6: the digest AQ composes for each supervisor
-- (design §7.2). One row per composition, delivered or not: `message_id` is
-- the inbox message when it was delivered. The server keeps the newest
-- `mail_retained_messages` rows per supervisor. `message_id` names no row,
-- because supervisor mail rolls. Additive: a build without the flag never
-- reads or writes the table.
CREATE TABLE supervisor_digests (
    conversation_id UUID NOT NULL REFERENCES supervisor_conversation_ids(conversation_id),
    composed_at_ms BIGINT NOT NULL CHECK (composed_at_ms > 0),
    findings_digest TEXT NOT NULL CHECK (findings_digest ~ '^sha256:[0-9a-f]{64}$'),
    message_id UUID,
    findings JSONB NOT NULL CHECK (jsonb_typeof(findings) = 'array'),
    PRIMARY KEY (conversation_id, composed_at_ms)
);

-- The digest reads each supervisor's newest commands and retries.
CREATE INDEX command_audit_supervisor ON command_audit(caller_id, recorded_at_ms)
    WHERE caller_kind = 'supervisor';

UPDATE meta SET value='202' WHERE key='state_format_version';
