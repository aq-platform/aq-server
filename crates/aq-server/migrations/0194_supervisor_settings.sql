-- Long-running supervisors P1: the `supervisor` Settings group and the global
-- supervisor's role text, beside the other Settings values in role_settings.
-- Additive: every column is nullable or defaulted, so an older server keeps
-- running on the migrated schema. NULL `supervisor` means the defaults; NULL
-- `global_supervisor_markdown` means the compiled global role text. The group
-- has its own revision column for the Settings fence
-- (`supervisor_revision` already belongs to the project supervisor document).
ALTER TABLE role_settings
    ADD COLUMN supervisor JSONB,
    ADD COLUMN supervisor_limits_revision BIGINT NOT NULL DEFAULT 0,
    ADD COLUMN global_supervisor_markdown TEXT,
    ADD COLUMN global_supervisor_revision BIGINT NOT NULL DEFAULT 0;

UPDATE meta SET value='194' WHERE key='state_format_version';
