-- A hold may describe a host refusal. Only returns carry update_from_main.
-- Keep the byte limit and the required return flag from migration 144.
SET LOCAL lock_timeout = '5s';
ALTER TABLE delivery_decisions
    DROP CONSTRAINT delivery_decisions_check,
    ADD CHECK (decision = 'returned' OR update_from_main IS NULL),
    ADD CHECK (decision <> 'completed' OR detail IS NULL);
SET LOCAL lock_timeout TO DEFAULT;
UPDATE meta SET value='288' WHERE key='state_format_version';
