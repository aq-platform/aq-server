-- The playbook authoring limits become a Settings value read at every run:
-- agent deadline, turns, outcome size, case budgets, the server's own check
-- deadline and the finished runs kept. They replace the `[playbook_authoring]`
-- section of the server file, which is no longer read.
-- Additive: NULL means never saved, the defaults of the build.
SET LOCAL lock_timeout = '5s';
ALTER TABLE role_settings
    ADD COLUMN authoring_limits JSONB,
    ADD COLUMN authoring_limits_revision BIGINT NOT NULL DEFAULT 0;

UPDATE meta SET value='205' WHERE key='state_format_version';
