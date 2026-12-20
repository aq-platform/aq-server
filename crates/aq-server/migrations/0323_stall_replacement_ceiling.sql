-- The stall ladder's replacement ceiling per lineage becomes the Setting
-- global.stall_limits.replacement_ceiling (default 1, 0 for no ceiling).
-- A row the application has not seeded yet is seeded with both fields.
UPDATE stall_settings
SET value = value || '{"replacement_ceiling": 1}'::jsonb
WHERE NOT value ? 'replacement_ceiling';

UPDATE meta SET value='323' WHERE key='state_format_version';
