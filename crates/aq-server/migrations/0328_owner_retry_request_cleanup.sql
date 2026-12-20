-- task.retry no longer attaches a retained-result approval to its intent, and
-- the intent's request is read back as the plain action request again.
ALTER TABLE owner_task_retry_intents DISABLE TRIGGER owner_task_retry_intent_guard;
UPDATE owner_task_retry_intents SET request=request-'policy_retry_approval'
 WHERE request ? 'policy_retry_approval';
ALTER TABLE owner_task_retry_intents ENABLE TRIGGER owner_task_retry_intent_guard;
DELETE FROM task_offer_refusals
 WHERE refusal->>'code' IN ('policy_retry_input_missing','retry_patch_exceeds_budget');
UPDATE meta SET value='328' WHERE key='state_format_version';
