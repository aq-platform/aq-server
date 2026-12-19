-- Operator-admitted environments are global without becoming AQ build bases.
SET LOCAL lock_timeout = '5s';
ALTER TABLE environment_versions
    ADD COLUMN prebuilt BOOLEAN NOT NULL DEFAULT false,
    ADD CHECK (NOT prebuilt OR project_id IS NULL);
SET LOCAL lock_timeout TO DEFAULT;
UPDATE meta SET value='298' WHERE key='state_format_version';
