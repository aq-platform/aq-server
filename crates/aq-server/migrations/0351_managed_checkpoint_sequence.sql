-- A live managed checkpoint uses the same import and receipt as a result
-- transfer. Only sequenced, confirmed imports can drive lost-attempt recovery.
SET LOCAL lock_timeout = '5s';
ALTER TABLE source_transfers ADD COLUMN checkpoint_sequence BIGINT CHECK (checkpoint_sequence > 0);
CREATE UNIQUE INDEX source_transfers_checkpoint_sequence
 ON source_transfers(attempt_id, checkpoint_sequence) WHERE checkpoint_sequence IS NOT NULL;
SET LOCAL lock_timeout TO DEFAULT;
UPDATE meta SET value='351' WHERE key='state_format_version';
