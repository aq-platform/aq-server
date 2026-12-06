-- Decision prompts and their receipts survive replacement of the current refusal.
SET LOCAL lock_timeout = '5s';
CREATE TABLE owner_gate_decisions (
    id UUID PRIMARY KEY,
    project_id UUID NOT NULL,
    project_revision BIGINT NOT NULL,
    workspace_id UUID NOT NULL,
    task_id UUID NOT NULL,
    task_version BIGINT NOT NULL,
    task_content_revision BIGINT NOT NULL,
    predecessor_id UUID,
    subject_digest BYTEA NOT NULL CHECK (octet_length(subject_digest) = 32),
    kind TEXT NOT NULL CHECK (kind = 'startup_over_limit'),
    input_bytes BIGINT NOT NULL CHECK (input_bytes > limit_bytes AND input_bytes <= 1048576),
    limit_bytes BIGINT NOT NULL CHECK (limit_bytes > 0),
    created_at_ms BIGINT NOT NULL
);
CREATE INDEX owner_gate_decisions_subject ON owner_gate_decisions (task_id, subject_digest);
ALTER TABLE task_offer_refusals ADD COLUMN owner_gate_decision UUID
    REFERENCES owner_gate_decisions(id);
CREATE FUNCTION clear_owner_gate_decision() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF (NEW.refusal, NEW.project_id) IS DISTINCT FROM (OLD.refusal, OLD.project_id) THEN
        NEW.owner_gate_decision = NULL;
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER offer_refusal_replaced BEFORE UPDATE OF refusal, project_id ON task_offer_refusals
    FOR EACH ROW EXECUTE FUNCTION clear_owner_gate_decision();

CREATE TABLE owner_gate_discord_prompts (
    message_id TEXT PRIMARY KEY,
    decision_id UUID NOT NULL REFERENCES owner_gate_decisions(id),
    revision BIGINT NOT NULL,
    owner_id UUID NOT NULL,
    discord_user TEXT NOT NULL,
    guild_id TEXT NOT NULL,
    channel_id TEXT NOT NULL,
    UNIQUE (decision_id, owner_id, discord_user, guild_id, channel_id)
);
CREATE TABLE owner_gate_replies (
    source TEXT NOT NULL CHECK (source IN ('chat', 'discord_button', 'discord_reply')),
    event_id TEXT NOT NULL,
    owner_id UUID NOT NULL,
    decision_id UUID NOT NULL REFERENCES owner_gate_decisions(id),
    request_digest BYTEA NOT NULL CHECK (octet_length(request_digest) = 32),
    origin JSONB NOT NULL,
    expected_revision BIGINT NOT NULL,
    choice TEXT CHECK (choice IN ('allow', 'keep_blocked')),
    disposition TEXT NOT NULL CHECK (disposition IN ('clarify', 'stale', 'released', 'kept')),
    acknowledgment TEXT NOT NULL,
    received_at_ms BIGINT NOT NULL,
    PRIMARY KEY (source, event_id)
);
CREATE UNIQUE INDEX owner_gate_one_answer ON owner_gate_replies (decision_id)
    WHERE disposition IN ('released', 'kept');
CREATE FUNCTION owner_gate_audit_immutable() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN RAISE EXCEPTION 'owner gate audit history is immutable'; END $$;
DO $$
DECLARE t text;
BEGIN
    FOREACH t IN ARRAY ARRAY['owner_gate_decisions','owner_gate_discord_prompts','owner_gate_replies']
    LOOP
        EXECUTE format('CREATE TRIGGER immutable_row BEFORE UPDATE OR DELETE ON %I
            FOR EACH ROW EXECUTE FUNCTION owner_gate_audit_immutable()', t);
        EXECUTE format('CREATE TRIGGER immutable_all BEFORE TRUNCATE ON %I
            FOR EACH STATEMENT EXECUTE FUNCTION owner_gate_audit_immutable()', t);
    END LOOP;
END $$;
SET LOCAL lock_timeout TO DEFAULT;
UPDATE meta SET value='222' WHERE key='state_format_version';
