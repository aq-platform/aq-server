-- Task d5ee42e1. `task.retry` that reruns a held result records when it did.
-- While the result stays held, its check waits may merge the protected
-- target's current head into the task branch (the existing branch refresh,
-- `delivery_branch_refreshes`) and wait for the required checks on that new
-- head, instead of answering the old failed checks again, when those checks
-- failed on a head that lacks the target's current head. Additive: one
-- nullable column, so an older server keeps running.
SET LOCAL lock_timeout = '5s';
ALTER TABLE delivery_decisions
    ADD COLUMN retried_at_ms BIGINT CHECK (retried_at_ms IS NULL OR retried_at_ms > 0);
SET LOCAL lock_timeout TO DEFAULT;
UPDATE meta SET value='388' WHERE key='state_format_version';
