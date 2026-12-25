-- Self-repair R7/R8. A comment says whether it is input to its task: something
-- the next attempt can act on, unlike a status note. Only an input comment
-- ends a hold or gives a returned result another try. Older comments by people
-- all counted as input, so they keep counting and no recorded digest moves.
SET LOCAL lock_timeout = '5s';
ALTER TABLE task_comments ADD COLUMN input boolean NOT NULL DEFAULT false;
UPDATE task_comments SET input=true WHERE author_kind IN ('owner','supervisor');
-- A retry-budget hold (`ends_on` 'limit_or_input') ends on new input, or once
-- the task's count is under the current Setting `max_attempts`; a change of the
-- Setting's stored value alone ends nothing. `value` is the Setting when held.
ALTER TABLE task_holds DROP CONSTRAINT task_holds_ends_on_check;
ALTER TABLE task_holds ADD CONSTRAINT task_holds_ends_on_check
  CHECK (ends_on->>'on' IN ('new_attempt','setting','limit_or_input','input','fleet_or_input','command','ref_moved'));
CREATE OR REPLACE FUNCTION task_hold_ends_on(reason text) RETURNS jsonb LANGUAGE sql STABLE AS $$
  SELECT CASE
    WHEN reason IN ('stall_quarantined','owner_question_pending','delivery_policy_held',
      'returns_exhausted','delivery_result_held')
      THEN '{"on":"input","input":null,"graph_version":null}'::jsonb
    WHEN reason='never_granted_retry_bound_exhausted'
      THEN '{"on":"fleet_or_input","input":null,"fleet":null,"graph_version":null}'::jsonb
    WHEN reason='paused' THEN '{"on":"command","command":"task.resume"}'::jsonb
    WHEN reason='lineage_cost_budget_exhausted' THEN jsonb_build_object('on','setting',
      'setting','max_cost_microunits','value',(SELECT s.selection_defaults->'max_cost_microunits' FROM role_settings s WHERE s.singleton))
    WHEN reason LIKE '%\_budget\_exhausted' THEN jsonb_build_object('on','limit_or_input',
      'setting','max_attempts','value',(SELECT s.selection_defaults->'max_attempts' FROM role_settings s WHERE s.singleton),
      'input',NULL,'graph_version',NULL)
    ELSE '{"on":"new_attempt"}'::jsonb END
$$;
UPDATE task_holds SET ends_on=ends_on||'{"on":"limit_or_input","input":null,"graph_version":null}'::jsonb
  WHERE cleared_at IS NULL AND ends_on->>'on'='setting' AND ends_on->>'setting'='max_attempts';
SET LOCAL lock_timeout TO DEFAULT;
UPDATE meta SET value='360' WHERE key='state_format_version';
