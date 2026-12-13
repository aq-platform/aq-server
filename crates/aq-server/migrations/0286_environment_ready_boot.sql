-- Readiness observed before this migration remains usable for ordinary offers.
-- Hosted Git and PostgreSQL offers require readiness from the current boot.
ALTER TABLE environment_ready ADD COLUMN boot_id UUID;
UPDATE meta SET value='286' WHERE key='state_format_version';
