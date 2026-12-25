-- A repair that lands ends the stop it placed. Its row and evidence stay as
-- the record of that episode, and the same failure can then repeat and be
-- filed again: one open repair per signature, not one for all time.
ALTER TABLE recovery_repairs ADD COLUMN landed_at_ms bigint;
ALTER TABLE recovery_repairs DROP CONSTRAINT recovery_repairs_pkey;
ALTER TABLE recovery_repairs ADD PRIMARY KEY (task_id);
CREATE UNIQUE INDEX recovery_repairs_open ON recovery_repairs (signature) WHERE landed_at_ms IS NULL;

UPDATE meta SET value='371' WHERE key='state_format_version';
