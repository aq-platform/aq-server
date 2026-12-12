-- Scoped library metadata is independent of the legacy engine grant scope.
-- Old servers continue to use kind, scope and Settings documents unchanged.
ALTER TABLE playbook_sources
    ADD COLUMN name TEXT,
    ADD COLUMN project_id UUID,
    ADD COLUMN description_markdown TEXT,
    ADD CONSTRAINT playbook_sources_child_has_no_description
        CHECK (parent_source_id IS NULL OR description_markdown IS NULL);
CREATE UNIQUE INDEX playbook_sources_scope_name
    ON playbook_sources (COALESCE(project_id::text, ''), COALESCE(name, id))
    WHERE deleted_at_ms IS NULL;
UPDATE playbook_sources s SET description_markdown = COALESCE(CASE s.id
    WHEN 'delivery' THEN r.delivery_markdown WHEN 'routing' THEN r.routing_markdown END, '')
    FROM role_settings r
    WHERE r.singleton AND s.id IN ('delivery', 'routing') AND s.description_markdown IS NULL;

-- These keys are read by the S1 deletion guard. Assignment UI and runtime
-- selection are introduced separately; an empty project value uses the default.
CREATE TABLE playbook_library_settings (
    key TEXT PRIMARY KEY,
    value JSONB NOT NULL,
    revision BIGINT NOT NULL DEFAULT 1 CHECK (revision > 0)
);
INSERT INTO playbook_library_settings(key,value) VALUES
    ('global.playbooks.delivery', '"delivery"'),
    ('global.playbooks.routing', '"routing"');
ALTER TABLE playbook_authoring_runs
    ADD COLUMN differences JSONB NOT NULL DEFAULT '[]'::jsonb,
    ADD COLUMN pending_claim JSONB,
    ADD COLUMN comparison_intended BOOLEAN NOT NULL DEFAULT FALSE;
UPDATE meta SET value='277' WHERE key='state_format_version';
