-- Description provenance is independent of the actor who starts a compile.
-- Existing and feature-off compiles do not generate retroactive inbox mail.
CREATE TABLE playbook_library_edits (
    source_id TEXT NOT NULL REFERENCES playbook_sources(id),
    revision BIGINT NOT NULL,
    edited_by JSONB NOT NULL,
    edited_at_ms BIGINT NOT NULL,
    PRIMARY KEY(source_id, revision)
);
ALTER TABLE playbook_authoring_runs
    ADD COLUMN compile_notice_pending BOOLEAN NOT NULL DEFAULT FALSE;
CREATE INDEX playbook_pending_notices ON playbook_authoring_runs(id)
    WHERE compile_notice_pending AND status NOT IN ('running', 'saved');
UPDATE meta SET value='295' WHERE key='state_format_version';
