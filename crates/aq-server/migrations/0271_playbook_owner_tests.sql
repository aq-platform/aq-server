-- Requirements belong to the source, independently of generated case files.
ALTER TABLE playbook_sources ADD COLUMN owner_tests_revision BIGINT NOT NULL DEFAULT 0;
CREATE TABLE playbook_owner_tests (
    id UUID PRIMARY KEY,
    source_id TEXT NOT NULL REFERENCES playbook_sources(id) ON DELETE CASCADE,
    playbook TEXT NOT NULL,
    name TEXT NOT NULL,
    situation TEXT NOT NULL,
    case_json JSONB,
    last_result JSONB,
    UNIQUE(source_id, playbook, name)
);
UPDATE meta SET value='271' WHERE key='state_format_version';
