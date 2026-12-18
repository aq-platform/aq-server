-- Task d5580838: the orphan reaper asks whether a linked verified export is
-- still protected once per row, every second. On PostgreSQL 17 each call of
-- the SQL function re-plans the SQL functions it calls
-- (sealed_attempt_live, profiled_never_granted_valid, ...), about 2 ms per
-- protected export, so a few hundred retained exports made each scan take
-- most of a second. The set form below answers for many exports in one
-- statement, so its nested functions are planned once per scan. The predicate
-- is that of 0281, unchanged, with one exact short cut: an attempt whose hot
-- status is not 'never_granted' cannot have a valid never-granted closure
-- (profiled_never_granted_valid requires that status of the same hot row), so
-- that function is only called when it can return true.
SET LOCAL lock_timeout='5s';

CREATE FUNCTION profiled_source_exports_protected(p_operations UUID[]) RETURNS SETOF UUID
LANGUAGE sql STABLE AS $$
 SELECT DISTINCT links.operation_id
 FROM (
  SELECT attempt_id,operation_id FROM profiled_launch_source_exports WHERE operation_id=ANY(p_operations)
  UNION
  SELECT attempt_id,profiled_export_operation_id FROM source_bases WHERE profiled_export_operation_id=ANY(p_operations)
 ) links
 JOIN execution_attempts a USING(attempt_id)
 LEFT JOIN profiled_authority_hot h USING(attempt_id)
 JOIN profiled_launches l USING(attempt_id)
 WHERE sealed_attempt_live(a.attempt_id)
    OR (COALESCE(h.state#>>'{retention,kind}','unknown') NOT IN ('retained','not_required')
        AND NOT (h.state->>'status' IS NOT DISTINCT FROM 'never_granted'
                 AND profiled_never_granted_valid(a.attempt_id))
        AND NOT sealed_abandoned_launch_closed(a.attempt_id))
    OR (EXISTS (SELECT 1 FROM profiled_replacement_releases r WHERE r.attempt_id=a.attempt_id)
        AND NOT EXISTS (SELECT 1 FROM task_fresh_starts f WHERE f.attempt_id=a.attempt_id)
        AND NOT EXISTS (
         SELECT 1 FROM execution_attempts later
         JOIN profiled_launches launch USING(attempt_id)
         WHERE later.task_id=a.task_id
           AND (launch.launch_binding->>'assignment_generation')::BIGINT >=
               (l.launch_binding->>'assignment_generation')::BIGINT
           AND (EXISTS (SELECT 1 FROM profiled_stopped_dispositions d WHERE d.attempt_id=later.attempt_id)
                OR (later.attempt_id<>a.attempt_id AND NOT sealed_attempt_live(later.attempt_id)
                    AND NOT profiled_never_granted_valid(later.attempt_id)
                    AND EXISTS (SELECT 1 FROM profiled_authority_hot hot WHERE hot.attempt_id=later.attempt_id
                                AND hot.state->'grant'<>'null'::jsonb)))))
$$;

-- One definition of protection: the per-export form is the set form.
CREATE OR REPLACE FUNCTION profiled_source_export_protected(p_operation UUID) RETURNS BOOLEAN
LANGUAGE sql STABLE AS $$
 SELECT EXISTS (SELECT 1 FROM profiled_source_exports_protected(ARRAY[p_operation]))
$$;

SET LOCAL lock_timeout TO DEFAULT;
UPDATE meta SET value='306' WHERE key='state_format_version';
