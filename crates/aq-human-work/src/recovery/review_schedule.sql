-- Findings can group several blocked tasks under one upstream review.
-- Only expose the schedule. The upstream identity and reason can be private.
WITH candidates AS (
    SELECT key,value,value#>>'{status,kind}' AS status,
           (value#>>'{cause,project}'=$1 AND value#>>'{cause,task}'=$2) AS direct
    FROM supervisor_followthrough, jsonb_each(ledger->'findings')
    WHERE singleton AND value#>>'{cause,mechanism}'='hold_review'
)
SELECT CASE WHEN status='escalated' THEN 'global_supervisor'
            ELSE value#>>'{owner,kind}' END,
       CASE WHEN status='verifying' THEN 'pickup'
            WHEN direct THEN value#>>'{cause,state}' ELSE 'upstream' END,
       (value->>'next_check_ms')::bigint,
       CASE WHEN direct AND status<>'verifying' THEN (value#>>'{cause,since_ms}')::bigint END,
       CASE WHEN direct AND status<>'verifying' THEN (value->>'last_reviewed_at_ms')::bigint END,
       direct
FROM candidates
WHERE (status IN ('recovering','escalated') AND (
        (direct AND value#>>'{cause,subject}'=$3 AND value#>>'{cause,state}'=$4)
     OR (NOT direct AND $5::bool AND value->'affected'->($2::text)->>'project'=$1
                   AND value->'affected'->($2::text)->>'state'='waiting')))
   OR (status='verifying' AND direct AND $6::bool)
ORDER BY direct DESC, (value#>>'{status,cleared_at_ms}')::bigint DESC NULLS LAST, 3, key
LIMIT 1
