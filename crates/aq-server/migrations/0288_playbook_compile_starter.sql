-- Retain the initiator on the compile, independently of its internal task.
ALTER TABLE playbook_authoring_runs ADD COLUMN started_by JSONB;
UPDATE meta SET value='288' WHERE key='state_format_version';
