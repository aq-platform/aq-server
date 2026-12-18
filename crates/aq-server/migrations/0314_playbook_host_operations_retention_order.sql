-- Task 90800000: the rolling deletion of finished host operations
-- (aq_playbook_host::retention) ordered by completed_at_ms DESC NULLS LAST,
-- operation_id DESC, which playbook_host_operations_completed (ASC, no
-- operation_id) cannot serve. Every pass therefore read and sorted every
-- finished operation of the namespace generation and asked
-- playbook_run_finished for every effect, before skipping keep_finished rows.
-- At 60,000 operations one pass took 3.7 s, past the bridge's 2 s statement
-- timeout, so nothing was deleted and the next pass was slower still. This
-- index serves the pass in its own order, keyed without NULLs, so the newest
-- keep_finished rows are skipped in the index and only the older ones are
-- checked.
-- A lock that is not granted in 5 s fails this migration (55P03) instead of
-- hanging startup: the whole migration transaction rolls back and the server
-- exits, to retry.
SET LOCAL lock_timeout = '5s';
CREATE INDEX playbook_host_operations_retention ON playbook_host_operations
 (namespace_id,generation,(COALESCE(completed_at_ms,-1)) DESC,operation_id DESC)
 WHERE status<>'running';
SET LOCAL lock_timeout TO DEFAULT;
UPDATE meta SET value='314' WHERE key='state_format_version';
