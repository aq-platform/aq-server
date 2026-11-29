-- A project pause (long-running supervisors P8): `{by, reason, at_ms}`, or NULL
-- when the project is not paused. It is a mechanism kept beside the binding, not
-- a revision of it: a paused project admits no new attempt and runs no delivery
-- merge, running attempts continue, and a binding replacement leaves it alone.
ALTER TABLE project_execution_bindings ADD COLUMN paused JSONB;

UPDATE meta SET value='197' WHERE key='state_format_version';
