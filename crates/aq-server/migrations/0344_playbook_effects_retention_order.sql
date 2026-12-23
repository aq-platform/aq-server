-- Task 38ec75aa: the rolling deletion of finished playbook effects
-- (aq_playbook_host::retention) ordered by created_at_ms DESC, intent_id DESC
-- and applied every filter (playbook_run_finished, running host operations,
-- unanswered review decisions) before OFFSET keep_finished. Every pass therefore
-- read, checked and sorted every finished effect of the namespace generation,
-- whatever delete_batch was. On a delivery backlog one pass ran into the
-- bridge's 2 s statement timeout, holding the namespace row lock, a bridge
-- connection and the driver gate, deleted nothing, and the next pass was slower.
-- This index serves the pass in its own order, so the newest keep_finished
-- finished effects are skipped in the index and only the next delete_batch are
-- checked. playbook_effects holds tens of thousands of rows per namespace, and
-- migrations run in one transaction, so the index is built in place (as 0314).
-- A lock that is not granted in 5 s fails this migration (55P03) instead of
-- hanging startup: the whole migration transaction rolls back and the server
-- exits, to retry.
SET LOCAL lock_timeout = '5s';
CREATE INDEX playbook_effects_retention ON playbook_effects
 (namespace_id,generation,created_at_ms DESC,intent_id DESC)
 WHERE status<>'pending';
SET LOCAL lock_timeout TO DEFAULT;
UPDATE meta SET value='344' WHERE key='state_format_version';
