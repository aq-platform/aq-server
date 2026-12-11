-- One source document yields a parent playbook and its children. A child is
-- its own source row, bound to `<parent binding>.<child name>`, with no
-- document of its own: it names its parent. Its authoring runs name the
-- parent's run that produced them, so a set is saved, activated and rolled
-- back together.
ALTER TABLE playbook_sources
    ADD COLUMN parent_source_id TEXT REFERENCES playbook_sources(id),
    -- The child's name in its parent's document.
    ADD COLUMN child_name TEXT,
    ADD CONSTRAINT playbook_sources_child_named
        CHECK ((parent_source_id IS NULL) = (child_name IS NULL)),
    ADD CONSTRAINT playbook_sources_child_has_no_document
        CHECK (parent_source_id IS NULL OR markdown IS NULL);
ALTER TABLE playbook_sources DROP CONSTRAINT playbook_sources_check;
ALTER TABLE playbook_sources ADD CONSTRAINT playbook_sources_registered_document
    CHECK (kind <> 'registered' OR markdown IS NOT NULL OR parent_source_id IS NOT NULL);
CREATE INDEX playbook_sources_parent ON playbook_sources(parent_source_id)
    WHERE parent_source_id IS NOT NULL;
CREATE UNIQUE INDEX playbook_sources_child_name ON playbook_sources(parent_source_id, child_name)
    WHERE parent_source_id IS NOT NULL;

ALTER TABLE playbook_authoring_runs
    ADD COLUMN parent_run_id BIGINT REFERENCES playbook_authoring_runs(id) ON DELETE CASCADE,
    ADD COLUMN previous_run_id BIGINT REFERENCES playbook_authoring_runs(id) ON DELETE SET NULL,
    -- A child run's description: its section of the parent's document.
    ADD COLUMN description TEXT;
CREATE INDEX playbook_authoring_runs_parent ON playbook_authoring_runs(parent_run_id)
    WHERE parent_run_id IS NOT NULL;
CREATE INDEX playbook_authoring_runs_previous ON playbook_authoring_runs(previous_run_id)
    WHERE previous_run_id IS NOT NULL;

-- Authoring runs compile with a complex-level agent unless Settings says otherwise.
UPDATE internal_work_settings
   SET document = jsonb_set(
           CASE WHEN jsonb_typeof(document->'overrides') = 'object' THEN document
                ELSE jsonb_set(document, '{overrides}', '{}'::jsonb) END,
           '{overrides,playbook_compilation}', '"complex-high"'::jsonb)
 WHERE singleton
   AND (document->'overrides'->'playbook_compilation' IS NULL
        OR document->'overrides'->'playbook_compilation' = 'null'::jsonb);

UPDATE meta SET value='266' WHERE key='state_format_version';
