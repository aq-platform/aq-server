-- Self-repair WS3 (P24, P26, P6): every task hold names the event that ends
-- it, and the scheduler re-checks that event on each poll of the held task
-- (aq-machine-control `holds::recheck`). `ends_on->>'on'` is one of:
--   new_attempt     a new attempt or the release of its claim (as before)
--   setting         the Selection Setting `setting` no longer has `value`
--   input           the task's input fingerprint changed: its Graph version
--                   (text, criteria, dependencies), comments by a person or
--                   supervisor, answered questions, workspace grants
--   fleet_or_input  the input, or a node's boot or worker build, changed
--   command         only `command` (task.resume) ends it
-- Every hold but a new_attempt one survives claim release and fences attempt
-- inserts. An owner override still ends any hold but a pause. A pause may
-- come before the task's first attempt, so it may name none.
ALTER TABLE task_holds ADD COLUMN ends_on jsonb NOT NULL DEFAULT '{"on":"new_attempt"}'
  CHECK (ends_on->>'on' IN ('new_attempt','setting','input','fleet_or_input','command'));
ALTER TABLE task_holds ALTER COLUMN ends_on DROP DEFAULT;
ALTER TABLE task_holds ALTER COLUMN attempt_id DROP NOT NULL;
ALTER TABLE task_holds DROP CONSTRAINT task_holds_attempts_check;
ALTER TABLE task_holds ADD CONSTRAINT task_holds_attempts_check
  CHECK (attempts >= 0 AND (attempt_id IS NOT NULL OR reason='paused'));
ALTER TABLE task_holds DROP CONSTRAINT task_holds_cleared_by_check;
ALTER TABLE task_holds ADD CONSTRAINT task_holds_cleared_by_check
  CHECK (cleared_by IN ('new_attempt','claim_released','task_closed','owner_override',
    'settings_reevaluation','ended','superseded'));
-- What ends a hold of `reason` recorded without it (holds::note writes it with
-- its fingerprints). Fingerprints and the Graph version left null here are
-- recorded by the first re-check (holds::recheck).
CREATE FUNCTION task_hold_ends_on(reason text) RETURNS jsonb LANGUAGE sql STABLE AS $$
  SELECT CASE
    WHEN reason IN ('stall_quarantined','owner_question_pending','delivery_policy_held',
      'returns_exhausted','delivery_result_held')
      THEN '{"on":"input","input":null,"graph_version":null}'::jsonb
    WHEN reason='never_granted_retry_bound_exhausted'
      THEN '{"on":"fleet_or_input","input":null,"fleet":null,"graph_version":null}'::jsonb
    WHEN reason='paused' THEN '{"on":"command","command":"task.resume"}'::jsonb
    WHEN reason='lineage_cost_budget_exhausted' THEN jsonb_build_object('on','setting',
      'setting','max_cost_microunits','value',(SELECT s.selection_defaults->'max_cost_microunits' FROM role_settings s WHERE s.singleton))
    WHEN reason LIKE '%\_budget\_exhausted' THEN jsonb_build_object('on','setting',
      'setting','max_attempts','value',(SELECT s.selection_defaults->'max_attempts' FROM role_settings s WHERE s.singleton))
    ELSE '{"on":"new_attempt"}'::jsonb END
$$;
CREATE FUNCTION task_holds_ends_on() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  NEW.ends_on := COALESCE(NEW.ends_on, task_hold_ends_on(NEW.reason));
  RETURN NEW;
END $$;
CREATE TRIGGER task_holds_ends_on BEFORE INSERT ON task_holds
  FOR EACH ROW EXECUTE FUNCTION task_holds_ends_on();
-- It only fills a default, so it fires for replicated and restored rows too.
ALTER TABLE task_holds ENABLE ALWAYS TRIGGER task_holds_ends_on;
UPDATE task_holds SET ends_on=task_hold_ends_on(reason) WHERE cleared_at IS NULL;
CREATE OR REPLACE VIEW task_holds_current AS
  SELECT h.* FROM task_holds h WHERE h.cleared_at IS NULL
  AND h.attempts = (SELECT count(*) FROM execution_attempts a WHERE a.task_id = h.task_id);
-- The task's gate: a hold that survives claim release, or delivery's held result.
CREATE OR REPLACE FUNCTION task_owner_hold_reason(task uuid) RETURNS text LANGUAGE sql STABLE AS $$
 SELECT reason FROM (
  SELECT h.reason FROM task_holds h WHERE h.task_id=task AND h.cleared_at IS NULL
    AND h.ends_on->>'on'<>'new_attempt'
  UNION ALL
  SELECT CASE d.reason WHEN 'returns_exhausted' THEN 'returns_exhausted'
    ELSE 'delivery_policy_held' END
  FROM delivery_decisions d JOIN profiled_result_heads r ON r.report_id=d.result_id
    JOIN execution_attempts a ON a.attempt_id=r.attempt_id AND a.task_id=d.task_id
  WHERE d.task_id=task AND d.decision='held'
    AND (d.reason IN ('policy','returns_exhausted','owner_draft','actorless_lineage','supervisor_dequeued',
        'delivery_result_not_deliverable','publication_host_refused')
      OR (d.reason='not_mergeable' AND EXISTS(SELECT 1 FROM playbook_host_operations o
        WHERE o.command_name='pull_request.merge' AND o.subject_id=d.task_id::text
          AND o.request#>>'{result_ready,result_id}'=d.result_id::text
          AND o.request->>'pull_request_intervention'='dequeue')))
    AND NOT EXISTS(SELECT 1 FROM task_limit_overrides o WHERE o.task_id=task
      AND o.attempt_id=a.attempt_id AND o.recorded_at_ms>=d.decided_at_ms)
    AND NOT EXISTS(SELECT 1 FROM task_fresh_starts f WHERE f.task_id=task
      AND f.attempt_id=a.attempt_id AND f.recorded_at_ms>=d.decided_at_ms)
    AND NOT EXISTS(SELECT 1 FROM profiled_stopped_dispositions x WHERE x.attempt_id=a.attempt_id
      AND x.receipt->>'reason' <> 'hold_expired')
 ) gates ORDER BY reason LIMIT 1
$$;
CREATE OR REPLACE FUNCTION task_holds_clear() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
 IF TG_OP = 'INSERT' THEN
  IF task_owner_hold_reason(NEW.task_id) IS NOT NULL THEN
   RAISE EXCEPTION 'task hold requires its ending event' USING ERRCODE='23514';
  END IF;
  UPDATE task_holds SET cleared_at=now(),cleared_by='new_attempt'
    WHERE task_id=NEW.task_id AND cleared_at IS NULL;
 ELSIF OLD.holds_task AND NOT NEW.holds_task THEN
  UPDATE task_holds SET cleared_at=now(),cleared_by='claim_released'
    WHERE task_id=NEW.task_id AND cleared_at IS NULL
    AND (ends_on->>'on'='new_attempt'
      OR (ends_on->>'on'<>'command' AND current_setting('aq.stopped_disposition_owner',true)='1'
        AND EXISTS(SELECT 1 FROM profiled_stopped_dispositions x WHERE x.attempt_id=OLD.attempt_id
          AND x.receipt->>'reason' <> 'hold_expired')));
 END IF;
 RETURN NULL;
END $$;
UPDATE meta SET value='326' WHERE key='state_format_version';
