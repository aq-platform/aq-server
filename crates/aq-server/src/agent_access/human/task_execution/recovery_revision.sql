-- Reconstruct missing checks even if no worker polls this project. A new
-- binding must never inherit a retry operation or the old source evidence.
WITH held AS MATERIALIZED (
    SELECT t.project_id, b.revision, t.task_id, t.attempt_id, t.reason
    FROM task_holds_current t
    JOIN project_execution_bindings b USING (project_id)
    JOIN execution_attempts a USING (task_id, attempt_id)
    WHERE t.reason='replacement_project_revision_changed' AND b.deleted IS NULL
      AND b.binding->>'enabled'='true'
      AND (a.holds_task OR NOT EXISTS (
          SELECT FROM execution_attempts newer WHERE newer.task_id=t.task_id AND newer.holds_task))
      AND a.kind='profiled_v1'
      AND NOT EXISTS (
          SELECT FROM task_attempt_recovery r
          WHERE r.attempt_id=t.attempt_id AND r.project_revision=b.revision
            AND r.next_check_at_ms IS NOT NULL)
    ORDER BY t.held_at, t.task_id LIMIT 16
), retire AS (
    UPDATE task_attempt_recovery r SET next_check_at_ms=NULL
    FROM held h WHERE r.attempt_id=h.attempt_id AND r.project_id=h.project_id
      AND r.project_revision<h.revision AND r.next_check_at_ms IS NOT NULL
)
INSERT INTO task_attempt_recovery
    (project_id, project_revision, task_id, attempt_id, blocker, owner, action, next_check_at_ms)
SELECT project_id, revision, task_id, attempt_id, reason, 'project_supervisor', 'review_project_revision', $1
FROM held
ON CONFLICT (attempt_id, project_revision) DO UPDATE SET
    blocker=excluded.blocker, owner=excluded.owner, action=excluded.action,
    next_check_at_ms=excluded.next_check_at_ms
WHERE task_attempt_recovery.next_check_at_ms IS NULL
