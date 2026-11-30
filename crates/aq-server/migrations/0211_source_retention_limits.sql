-- The source-retention byte limits become a Settings value read at every use:
-- the staging cap and the bundle cap. They replace `max_staging_bytes` and
-- `max_bundle_bytes` of the `[source_retention]` section of the server file,
-- which are no longer read.
-- Additive: NULL means never saved, the defaults of the build.
SET LOCAL lock_timeout = '5s';
ALTER TABLE role_settings
    ADD COLUMN source_retention_limits JSONB,
    ADD COLUMN source_retention_limits_revision BIGINT NOT NULL DEFAULT 0;

UPDATE meta SET value='211' WHERE key='state_format_version';
