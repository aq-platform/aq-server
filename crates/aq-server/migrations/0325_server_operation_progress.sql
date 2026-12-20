-- server.restart / server.deploy progress: the phases the host has started
-- (build, migrate, activate, restart, health, rollback), each with when, as
-- [{"phase": ..., "at_ms": ...}] oldest first. The server copies them from
-- the host's spool while the operation is open, so a long step shows where it
-- is before the receipt arrives.
SET LOCAL lock_timeout = '5s';
ALTER TABLE server_operations
    ADD COLUMN progress JSONB NOT NULL DEFAULT '[]'::jsonb
        CHECK (jsonb_typeof(progress) = 'array');
UPDATE meta SET value='325' WHERE key='state_format_version';
