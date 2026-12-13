-- Spec 0023 S7: task provenance and nesting survive server restarts.
ALTER TABLE playbook_admissions ADD COLUMN started_by_task UUID;
ALTER TABLE playbook_admissions ADD COLUMN run_depth BIGINT NOT NULL DEFAULT 0 CHECK (run_depth >= 0);
UPDATE meta SET value='280' WHERE key='state_format_version';
