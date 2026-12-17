-- Only a fresh worker report at submission identifies the authorized hold.
-- Leave earlier orders unbound rather than assuming a later hold is the same.
SET LOCAL lock_timeout = '5s';
ALTER TABLE worker_diagnostic_jobs ADD COLUMN slot_release_target jsonb;
UPDATE meta SET value='297' WHERE key='state_format_version';
