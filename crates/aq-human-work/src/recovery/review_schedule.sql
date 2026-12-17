-- Findings can group several blocked tasks under one upstream review.
-- Only expose the schedule. The upstream identity and reason can be private.
WITH candidates AS (
    SELECT value, (value#>>'{cause,project}'=$1 AND value#>>'{cause,task}'=$2) AS direct
    FROM supervisor_followthrough, jsonb_each(ledger->'findings')
    WHERE singleton AND value#>>'{cause,mechanism}'='hold_review'
      AND value#>>'{status,kind}' IN ('recovering','escalated')
)
SELECT CASE WHEN value#>>'{status,kind}'='escalated' THEN 'global_supervisor'
            ELSE value#>>'{owner,kind}' END,
       CASE WHEN direct THEN value#>>'{cause,state}' ELSE 'upstream' END,
       (value->>'next_check_ms')::bigint,
       CASE WHEN direct THEN (value#>>'{cause,since_ms}')::bigint END,
       CASE WHEN direct THEN (value->>'last_reviewed_at_ms')::bigint END
FROM candidates
WHERE ($3::text IS NULL OR (direct AND value#>>'{cause,subject}'=$3 AND value#>>'{cause,state}'=$4))
  AND (direct OR (value->'affected'->($2::text)->>'project'=$1
                 AND value->'affected'->($2::text)->>'state'='waiting'))
ORDER BY direct DESC, 3
LIMIT 1
