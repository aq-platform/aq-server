-- The owner's admission receipt also scopes the copied version to one node.
-- Applying the schema alone neither registers nor approves an environment.
ALTER TABLE environment_versions ADD COLUMN desktop_pg_repair JSONB;
UPDATE meta SET value='305' WHERE key='state_format_version';
