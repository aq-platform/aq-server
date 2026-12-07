-- `project.delete`: a project's tombstone, `{by, supervisor_actor_id, reason,
-- at_ms, operation_id, revision}`, or NULL while the project exists. The row
-- is kept so that the revision history, the receipts and the task, result and
-- audit history that cite the project's id still resolve. A deleted project
-- leaves the project lists and refuses every later binding change.
-- Additive: a nullable column.
ALTER TABLE project_execution_bindings ADD COLUMN deleted JSONB
 CHECK (deleted IS NULL OR (jsonb_typeof(deleted)='object' AND octet_length(deleted::text)<=8192));

UPDATE meta SET value='235' WHERE key='state_format_version';
