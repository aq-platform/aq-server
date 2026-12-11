-- The choice a supervisor recommends when it escalates an open AQ owner
-- question or startup exception, kept as data so the dashboard's attention
-- list can name it. Escalations recorded before this migration keep NULL.
SET LOCAL lock_timeout = '5s';
ALTER TABLE owner_decision_escalations
 ADD COLUMN recommended_choice TEXT CHECK (recommended_choice IS NULL OR char_length(recommended_choice) BETWEEN 1 AND 200);
SET LOCAL lock_timeout TO DEFAULT;
UPDATE meta SET value='255' WHERE key='state_format_version';
