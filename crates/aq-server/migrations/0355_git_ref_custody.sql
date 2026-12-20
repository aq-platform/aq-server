-- Self-repair P54/P56: a stopped attempt's source custody is one read of its
-- task branch in aq-git, so receipt recovery and source-handoff dispositions
-- are gone. A result that reported changes its branch does not show yet is
-- held `source_push_owed` until the branch moves (`ends_on` 'ref_moved').
SET LOCAL lock_timeout = '5s';
DROP TABLE worker_receipt_recoveries;
DROP TABLE receipt_inventory_mismatches;
DROP TABLE source_handoff_dispositions;
UPDATE worker_diagnostic_receivers
    SET features=features - 'receipt_recovery_v1' - 'receipt_recovery_cached_v1';
ALTER TABLE task_holds DROP CONSTRAINT task_holds_ends_on_check;
ALTER TABLE task_holds ADD CONSTRAINT task_holds_ends_on_check
  CHECK (ends_on->>'on' IN ('new_attempt','setting','input','fleet_or_input','command','ref_moved'));
SET LOCAL lock_timeout TO DEFAULT;
UPDATE meta SET value='355' WHERE key='state_format_version';
