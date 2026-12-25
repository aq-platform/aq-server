SELECT t.base_task,
       (SELECT p.head
        FROM execution_attempts a
        JOIN delivery_git_grants g USING (attempt_id)
        JOIN delivery_pushed_results p USING (attempt_id)
        WHERE a.task_id = t.base_task AND g.repository_id = $3
          AND g.task_ref = $4 || t.base_task::text AND p.task_ref = g.task_ref
          AND p.head IS NOT NULL
        ORDER BY p.created_at DESC, p.report_id DESC LIMIT 1),
       COALESCE(
           (SELECT l.execution_spec #>> '{source,resolved_object,hex}'
            FROM execution_attempts a JOIN profiled_launches l USING (attempt_id)
            WHERE a.task_id = t.base_task
              AND l.execution_spec #>> '{source,project_id}' = $2::uuid::text
              AND l.execution_spec #>> '{source,repository_id}' = $3::uuid::text
              AND current_binding_generation($3, (l.execution_spec #>> '{source,repository_binding_generation}')::bigint)::text = $5
            ORDER BY l.offer_expires_at_ms, a.attempt_id LIMIT 1),
           (SELECT g.base
            FROM execution_attempts a JOIN delivery_git_grants g USING (attempt_id)
            WHERE a.task_id = t.base_task AND g.repository_id = $3
              AND g.task_ref = $4 || t.base_task::text
            ORDER BY g.created_at, a.attempt_id LIMIT 1))
FROM research_tasks t
JOIN research_batches b ON b.id = t.batch_id
JOIN research_loops l ON l.id = b.loop_id
WHERE t.task_id = $1 AND l.project_id = $2 AND t.base_task IS NOT NULL
