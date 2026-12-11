-- Keep the host refusal code with the hold after the outbox is pruned.
SET LOCAL lock_timeout = '5s';

ALTER TABLE delivery_decisions
    DROP CONSTRAINT delivery_decisions_check,
    ADD CONSTRAINT delivery_decisions_check CHECK (
        decision = 'returned'
        OR (detail IS NULL AND update_from_main IS NULL)
        OR (decision = 'held' AND reason IS NOT DISTINCT FROM 'publication_host_refused'
            AND update_from_main IS NULL)
    );

SET LOCAL lock_timeout TO DEFAULT;
UPDATE meta SET value='266' WHERE key='state_format_version';
