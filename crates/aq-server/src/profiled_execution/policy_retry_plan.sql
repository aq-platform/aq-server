SELECT p.plan,p.plan_digest,a.operation_id,a.approval FROM retained_local_integrations p
JOIN owner_task_retry_intents i USING(operation_id,task_id,predecessor)
JOIN profiled_replacement_releases r ON r.attempt_id=p.predecessor AND r.task_id=p.task_id
LEFT JOIN LATERAL (
  SELECT j.operation_id,j.request->$4::text AS approval FROM owner_task_retry_intents j
  WHERE j.task_id=i.task_id AND j.predecessor=i.predecessor AND j.released_at IS NOT NULL
    AND j.project_id=i.project_id AND j.project_revision>=i.project_revision
    AND j.request ? $4::text
  ORDER BY ((j.request->$4::text)#>>'{task,version}')::bigint DESC,
           j.released_at DESC,j.operation_id DESC LIMIT 1
) a ON TRUE
WHERE p.task_id=$1 AND p.predecessor=$2 AND p.report_id=$3 AND i.released_at IS NOT NULL
  AND i.project_id::text=p.plan#>>'{evidence,project}'
  AND i.project_revision>=(p.plan#>>'{evidence,project_revision}')::bigint
