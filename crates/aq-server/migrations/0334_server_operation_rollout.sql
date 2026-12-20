-- server.deploy: a failed supervisor rollout keeps its cause with the
-- operation. The host receipt names the failing prove_delivery probe (and the
-- scope and canary it ran against, when known) and the redacted, bounded tail
-- of the rollout log; server.status and the owner notice show them. NULL when
-- the host reported none.
-- Additive: one nullable column.
SET LOCAL lock_timeout = '5s';
ALTER TABLE server_operations ADD COLUMN rollout JSONB;
UPDATE meta SET value='334' WHERE key='state_format_version';
