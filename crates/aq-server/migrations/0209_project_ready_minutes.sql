-- Additive: each capacity minute also counts ready tasks per project, so a
-- project supervisor's digest weighs idle slots against its own ready work.
-- Minutes sampled before this file have no per-project counts.
SET LOCAL lock_timeout = '5s';
ALTER TABLE performance_fleet_minutes ADD COLUMN ready_by_project JSONB NOT NULL DEFAULT '{}';
UPDATE meta SET value='209' WHERE key='state_format_version';
