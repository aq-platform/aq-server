-- A claim release is a resource transition, not authorization to retry held work.
-- Explicit owner dispositions set this transaction flag; owner retry records its
-- override and clears the hold itself. Expiry shares the flag, so an explicit
-- disposition receipt is also required. Transient recovery holds still clear.
-- The persisted result gate also applies after a delivery driver releases its claim,
-- before a scheduler has projected it into task_holds. An explicit override or
-- owner abandonment ends that gate; stop/effect/source reconciliation does not.
CREATE FUNCTION task_owner_hold_reason(task uuid) RETURNS text LANGUAGE sql STABLE AS $$
 SELECT reason FROM (
  SELECT h.reason FROM task_holds h WHERE h.task_id=task AND h.cleared_at IS NULL
    AND h.reason IN ('lineage_retry_budget_exhausted','lineage_cost_budget_exhausted',
      'never_granted_retry_bound_exhausted','replacement_policy_retry_budget_exhausted',
      'replacement_policy_time_budget_exhausted','returns_exhausted','delivery_policy_held',
      'delivery_result_held','stall_quarantined','owner_question_pending')
  UNION ALL
  SELECT CASE d.reason WHEN 'returns_exhausted' THEN 'returns_exhausted'
    ELSE 'delivery_policy_held' END
  FROM delivery_decisions d JOIN profiled_result_heads r ON r.report_id=d.result_id
    JOIN execution_attempts a ON a.attempt_id=r.attempt_id AND a.task_id=d.task_id
  WHERE d.task_id=task AND d.decision='held'
    AND (d.reason IN ('policy','returns_exhausted','owner_draft','actorless_lineage','supervisor_dequeued',
        'delivery_result_not_deliverable')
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
   RAISE EXCEPTION 'task owner hold requires explicit release' USING ERRCODE='23514';
  END IF;
  UPDATE task_holds SET cleared_at=now(),cleared_by='new_attempt'
    WHERE task_id=NEW.task_id AND cleared_at IS NULL;
 ELSIF OLD.holds_task AND NOT NEW.holds_task THEN
  UPDATE task_holds SET cleared_at=now(),cleared_by='claim_released'
    WHERE task_id=NEW.task_id AND cleared_at IS NULL
    AND ((current_setting('aq.stopped_disposition_owner',true)='1'
      AND EXISTS(SELECT 1 FROM profiled_stopped_dispositions x WHERE x.attempt_id=OLD.attempt_id
        AND x.receipt->>'reason' <> 'hold_expired'))
      OR reason NOT IN ('lineage_retry_budget_exhausted','lineage_cost_budget_exhausted',
        'never_granted_retry_bound_exhausted','replacement_policy_retry_budget_exhausted',
        'replacement_policy_time_budget_exhausted','returns_exhausted','delivery_policy_held',
        'delivery_result_held','stall_quarantined','owner_question_pending'));
 END IF;
 RETURN NULL;
END $$;
UPDATE meta SET value='267' WHERE key='state_format_version';
