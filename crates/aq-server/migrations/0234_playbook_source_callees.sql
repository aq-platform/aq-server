ALTER TABLE playbook_sources
    ADD COLUMN callees JSONB NOT NULL DEFAULT '[]' CHECK (jsonb_typeof(callees) = 'array');

ALTER TABLE playbook_authoring_runs ADD COLUMN refusal_code TEXT;

UPDATE meta SET value='234' WHERE key='state_format_version';
