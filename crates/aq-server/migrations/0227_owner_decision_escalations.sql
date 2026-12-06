-- Owner escalations bound to an actual open AQ decision (an F5 owner question
-- or a startup checkpoint exception) share the owner gate's Discord prompt and
-- reply receipts. The decision stays in its own table; nothing here is a gate.
SET LOCAL lock_timeout = '5s';
CREATE TABLE owner_decision_escalations (
    decision_id UUID NOT NULL,
    revision BIGINT NOT NULL CHECK (revision > 0),
    subject_kind TEXT NOT NULL CHECK (subject_kind IN ('startup', 'question')),
    project_id UUID NOT NULL,
    task_id UUID NOT NULL,
    choices JSONB NOT NULL CHECK (jsonb_typeof(choices) = 'array'
        AND jsonb_array_length(choices) BETWEEN 2 AND 6),
    content TEXT NOT NULL CHECK (char_length(content) BETWEEN 1 AND 2000),
    created_at_ms BIGINT NOT NULL,
    PRIMARY KEY (decision_id, revision)
);
CREATE TRIGGER immutable_row BEFORE UPDATE OR DELETE ON owner_decision_escalations
    FOR EACH ROW EXECUTE FUNCTION owner_gate_audit_immutable();
CREATE TRIGGER immutable_all BEFORE TRUNCATE ON owner_decision_escalations
    FOR EACH STATEMENT EXECUTE FUNCTION owner_gate_audit_immutable();
-- Unsuccessful prompt deliveries, so the supervisor can follow up once.
CREATE TABLE owner_decision_prompt_failures (
    decision_id UUID NOT NULL,
    revision BIGINT NOT NULL CHECK (revision > 0),
    failures BIGINT NOT NULL CHECK (failures > 0),
    first_failed_at_ms BIGINT NOT NULL,
    last_failed_at_ms BIGINT NOT NULL,
    PRIMARY KEY (decision_id, revision)
);

-- Prompts and replies name their subject kind. The decision row is checked
-- under lock by the shared action, so the startup-only references go.
ALTER TABLE owner_gate_discord_prompts DROP CONSTRAINT owner_gate_discord_prompts_decision_id_fkey;
ALTER TABLE owner_gate_discord_prompts ADD COLUMN subject_kind TEXT NOT NULL DEFAULT 'startup'
    CHECK (subject_kind IN ('startup', 'question'));
DO $$
DECLARE c text;
BEGIN
    SELECT conname INTO STRICT c FROM pg_constraint
     WHERE conrelid = 'owner_gate_discord_prompts'::regclass AND contype = 'u';
    EXECUTE format('ALTER TABLE owner_gate_discord_prompts DROP CONSTRAINT %I', c);
END $$;
ALTER TABLE owner_gate_discord_prompts ADD CONSTRAINT owner_gate_discord_prompts_one_per_revision
    UNIQUE (decision_id, revision, owner_id, discord_user, guild_id, channel_id);
ALTER TABLE owner_gate_replies DROP CONSTRAINT owner_gate_replies_decision_id_fkey;
ALTER TABLE owner_gate_replies ADD COLUMN subject_kind TEXT NOT NULL DEFAULT 'startup'
    CHECK (subject_kind IN ('startup', 'question'));
ALTER TABLE owner_gate_replies DROP CONSTRAINT owner_gate_replies_choice_check;
ALTER TABLE owner_gate_replies ADD CONSTRAINT owner_gate_replies_choice_check
    CHECK (choice IN ('allow', 'keep_blocked') OR choice ~ '^c[1-6]$');
ALTER TABLE owner_gate_replies DROP CONSTRAINT owner_gate_replies_disposition_check;
ALTER TABLE owner_gate_replies ADD CONSTRAINT owner_gate_replies_disposition_check
    CHECK (disposition IN ('clarify', 'stale', 'released', 'kept', 'answered'));
DROP INDEX owner_gate_one_answer;
CREATE UNIQUE INDEX owner_gate_one_answer ON owner_gate_replies (decision_id)
    WHERE disposition IN ('released', 'kept', 'answered');
SET LOCAL lock_timeout TO DEFAULT;
UPDATE meta SET value='227' WHERE key='state_format_version';
