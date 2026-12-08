-- An approved retry of a stopped failed result with a partial checkpoint on its task ref names
-- the exact proof it still waits for (aq_machine_control::failed_checkpoint::Gap). Additive: an
-- older server writes only the earlier codes, which stay admitted.
SET LOCAL lock_timeout = '5s';
ALTER TABLE owner_task_retry_intents DROP CONSTRAINT owner_task_retry_intents_wait_reason_check;
ALTER TABLE owner_task_retry_intents ADD CONSTRAINT owner_task_retry_intents_wait_reason_check
 CHECK(wait_reason IN ('replacement_prior_execution_uncertain','replacement_effects_unreconciled',
                       'replacement_source_retention_unknown','replacement_lineage_history_unknown',
                       'failed_checkpoint_source_missing','failed_checkpoint_head_mismatch',
                       'failed_checkpoint_head_superseded','failed_checkpoint_delivery_recorded',
                       'failed_checkpoint_effects_outstanding'));
SET LOCAL lock_timeout TO DEFAULT;
UPDATE meta SET value='237' WHERE key='state_format_version';
