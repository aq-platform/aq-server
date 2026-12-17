-- The three charge sources and the live-attempt view are the admission branch
-- of sealed_history_scoped (0167). Keep the source flags after deduplication
-- so a counterfactual release removes only the last live pin.
WITH pins AS MATERIALIZED (
    SELECT attempt_id, artifact_id FROM profiled_launch_artifacts
    WHERE attempt_id=ANY(ARRAY(SELECT attempt_id FROM sealed_live_attempt_ids))
), sources AS (
    SELECT artifact_id, count(*) AS attempt_pins, false AS recent, false AS staged
    FROM pins GROUP BY artifact_id
    UNION ALL
    SELECT a.artifact_id, 0, true, false FROM admission_artifacts a
    WHERE a.created_at_ms >= $2 - 600000 AND NOT a.offer_staged
      -- Keep the anti-check on the recent IDs. A hash anti-join can scan all
      -- retained launch links even when there are few recent uploads.
      AND NOT EXISTS(
          SELECT 1 FROM profiled_launch_artifacts l WHERE l.artifact_id=a.artifact_id OFFSET 0)
    UNION ALL
    SELECT DISTINCT p.artifact_id, 0, false, true
    FROM admission_offer_stages s JOIN admission_offer_stage_pins p USING(stage_id)
    WHERE s.closed_at_ms IS NULL AND s.expires_at_ms > $2
), charged AS MATERIALIZED (
    SELECT a.artifact_id, a.owner_key, a.bytes, a.created_at_ms, s.attempt_pins, s.recent, s.staged
    FROM (
        SELECT artifact_id, sum(attempt_pins) AS attempt_pins,
               bool_or(recent) AS recent, bool_or(staged) AS staged
        FROM sources GROUP BY artifact_id
    ) s JOIN LATERAL (
        -- Fetch metadata by the live ID. PostgreSQL can read a bytea datum's
        -- length without fetching its TOAST body. OFFSET keeps the key lookup.
        SELECT artifact_id, owner_key, octet_length(body)::bigint AS bytes, created_at_ms
        FROM admission_artifacts WHERE artifact_id=s.artifact_id OFFSET 0
    ) a ON true
), totals AS (
    SELECT owner_key, grouping(owner_key) AS global_total, count(*) AS charged_artifacts,
           coalesce(sum(bytes),0)::bigint AS charged_bytes,
           count(*) FILTER(WHERE recent) AS recent_unattached,
           max(created_at_ms + 600001) FILTER(WHERE recent) AS recent_unattached_expires_at_ms,
           count(*) FILTER(WHERE staged) AS live_offer_stage,
           count(*) FILTER(WHERE attempt_pins > 1) AS shared_between_attempts
    FROM charged GROUP BY GROUPING SETS ((owner_key),())
), server_budget AS (
    SELECT charged_artifacts, charged_bytes,
           greatest(charged_artifacts + headroom_rows - max_rows,0) AS artifacts_needed,
           greatest(charged_bytes + headroom_bytes - max_bytes,0) AS bytes_needed
    FROM totals CROSS JOIN sealed_history_limits()
    WHERE global_total=1 AND kind='admission_artifacts' AND scope='global'
), project_budgets AS (
    SELECT project_id, coalesce(t.charged_artifacts,0) AS charged_artifacts,
           coalesce(t.charged_bytes,0) AS charged_bytes,
           greatest(coalesce(t.charged_artifacts,0) + headroom_rows - max_rows,0) AS artifacts_needed,
           greatest(coalesce(t.charged_bytes,0) + headroom_bytes - max_bytes,0) AS bytes_needed
    FROM (SELECT DISTINCT unnest($1::uuid[]) AS project_id) requested
    LEFT JOIN totals t ON t.owner_key=requested.project_id::text
    CROSS JOIN sealed_history_limits()
    WHERE kind='admission_artifacts' AND scope='project'
), snapshots AS MATERIALIZED (
    SELECT p.project_id, to_jsonb(p)-'project_id' AS project, to_jsonb(s) AS server,
           coalesce(t.recent_unattached,0) AS recent_unattached,
           t.recent_unattached_expires_at_ms,
           coalesce(t.live_offer_stage,0) AS live_offer_stage,
           coalesce(t.shared_between_attempts,0) AS shared_between_attempts
    FROM project_budgets p CROSS JOIN server_budget s
    LEFT JOIN totals t ON t.owner_key=p.project_id::text
), held AS (
    SELECT * FROM snapshots
    WHERE (project->>'artifacts_needed')::bigint > 0 OR (project->>'bytes_needed')::bigint > 0
       OR (server->>'artifacts_needed')::bigint > 0 OR (server->>'bytes_needed')::bigint > 0
), yields AS (
    SELECT h.project_id, p.attempt_id, count(*) AS charged_artifacts,
           count(*) FILTER(WHERE c.attempt_pins=1 AND NOT c.staged) AS releasable_artifacts,
           coalesce(sum(c.bytes) FILTER(WHERE c.attempt_pins=1 AND NOT c.staged),0)::bigint AS releasable_bytes
    FROM held h JOIN charged c ON c.owner_key=h.project_id::text
    JOIN pins p USING(artifact_id)
    GROUP BY h.project_id, p.attempt_id
), ranked AS MATERIALIZED (
    SELECT y.*, a.task_id, a.holds_task,
           row_number() OVER (PARTITION BY y.project_id ORDER BY
               releasable_artifacts DESC, releasable_bytes DESC, y.attempt_id) AS rank
    FROM yields y JOIN execution_attempts a USING(attempt_id)
    WHERE $3 > 0
), candidates AS (
    SELECT y.project_id, y.rank,
           y.attempt_id, y.task_id, y.holds_task,
           s.attempt_id IS NOT NULL AND coalesce(hot.state#>>'{stop,kind}'='stopped',false) AS stopped,
           coalesce(hot.state->>'status',a.state->>'status') AS authority_status,
           y.charged_artifacts, y.releasable_artifacts, y.releasable_bytes,
           r.report_id, r.report_digest AS report_revision, pushed.head AS retained_result_head,
           CASE
             WHEN ancestry.operation_id IS NOT NULL THEN jsonb_build_object(
                 'kind','ancestry','operation_id',ancestry.operation_id,'reference',ancestry.evidence->>'reference',
                 'result_head',ancestry.original_head,'protected_head',ancestry.published_head)
             WHEN correction.operation_id IS NOT NULL THEN jsonb_build_object(
                 'kind','reviewed_revision','operation_id',correction.operation_id,
                 'reference','refs/heads/' || (correction.receipt#>>'{basis,target,default_branch}'),
                 'result_head',correction.receipt#>>'{basis,integration,amended_head}',
                 'protected_head',correction.receipt#>>'{basis,integration,main_head}')
             WHEN independent.operation_id IS NOT NULL THEN jsonb_build_object(
                 'kind','independent_delivery','operation_id',independent.operation_id,
                 'reference',independent.receipt#>>'{provenance,reference}',
                 'result_head',independent.delivered_head,'protected_head',independent.published_head)
             WHEN m.operation_id IS NOT NULL THEN jsonb_build_object(
                 'kind','exact_merge','operation_id',m.operation_id,'reference',m.target_ref,
                 'result_head',m.expected_head_sha,'protected_head',m.merge_sha)
           END AS protected_delivery,
           owner_decision.id AS owner_decision, publication.id AS publication_operation,
           th.reason AS task_hold, coalesce(d.reason,d.decision) AS delivery_hold,
           auto.reason AS settlement_hold, hot.state#>>'{retention,kind}' AS retention_state,
           EXISTS(SELECT 1 FROM source_transfers t WHERE t.attempt_id=y.attempt_id
                  AND t.state IN ('uploading','import_pending')) AS source_transfer_pending
    FROM ranked y JOIN execution_attempts a USING(attempt_id)
    LEFT JOIN profiled_authority_hot hot USING(attempt_id)
    LEFT JOIN profiled_stopped_receipts s USING(attempt_id)
    LEFT JOIN profiled_result_heads rh USING(attempt_id)
    LEFT JOIN profiled_result_reports r ON r.report_id=rh.report_id AND r.attempt_id=y.attempt_id
    LEFT JOIN delivery_pushed_results pushed ON pushed.report_id=r.report_id AND pushed.attempt_id=y.attempt_id
    LEFT JOIN delivery_ancestry_receipts ancestry ON ancestry.report_id=r.report_id AND ancestry.attempt_id=y.attempt_id
      AND ancestry.task_id=y.task_id AND ancestry.evidence->>'revision'=r.report_digest
    LEFT JOIN reviewed_revision_deliveries correction ON correction.report_id=r.report_id AND correction.task_id=y.task_id
    LEFT JOIN independent_delivery_decisions independent ON independent.report_id=r.report_id
      AND independent.attempt_id=y.attempt_id AND independent.task_id=y.task_id
    LEFT JOIN LATERAL (
        SELECT operation_id,target_ref,expected_head_sha,merge_sha FROM delivery_merge_evidence m
        WHERE m.project_id=y.project_id AND m.task_id=y.task_id AND m.attempt_id=y.attempt_id
          AND m.result_id=r.report_id AND m.expected_head_sha=pushed.head
        ORDER BY observed_at_ms DESC, operation_id DESC LIMIT 1
    ) m ON true
    LEFT JOIN task_holds_current th ON th.task_id=y.task_id AND th.project_id=y.project_id
    LEFT JOIN delivery_decisions d ON d.result_id=r.report_id AND d.task_id=y.task_id
    LEFT JOIN profiled_auto_settlements auto ON auto.report_id=r.report_id AND auto.attempt_id=y.attempt_id
    LEFT JOIN LATERAL (
        SELECT q.decision_id AS id FROM question_decisions q
        WHERE q.attempt_id=y.attempt_id AND q.project_id=y.project_id AND q.state='pending'
        UNION ALL
        SELECT d.decision_id FROM review_subjects rsub JOIN human_decision_requests d USING(subject_digest)
        WHERE rsub.report_id=r.report_id AND d.state='pending'
        ORDER BY id LIMIT 1
    ) owner_decision ON true
    LEFT JOIN LATERAL (
        SELECT o.operation_id AS id FROM playbook_host_operations o
        WHERE o.subject_id=y.task_id::text AND o.request#>>'{result_ready,result_id}'=r.report_id::text
          AND o.status='running' AND (o.command_name IN ('branch.publish','branch.renumber_migrations')
                                      OR o.command_name LIKE 'pull_request.%')
          AND NOT EXISTS(SELECT 1 FROM retained_publication_stale_markers s WHERE s.marker_id=o.operation_id)
        UNION ALL
        SELECT q.operation_id FROM retained_publication_redispatch_requests q WHERE q.report_id=r.report_id
          AND NOT EXISTS(SELECT 1 FROM retained_publication_redispatches p WHERE p.authorization_id=q.operation_id)
          AND (q.publication_operation_id IS NOT NULL OR NOT EXISTS(
               SELECT 1 FROM retained_publication_dispatches p WHERE p.report_id=q.report_id))
          AND NOT EXISTS(SELECT 1 FROM retained_publication_stale_markers s WHERE s.marker_id=q.operation_id)
        ORDER BY id LIMIT 1
    ) publication ON true
    WHERE y.rank <= $3
), detail AS (
    SELECT project_id, jsonb_agg(to_jsonb(c)-'project_id'-'rank' ORDER BY rank) AS candidates
    FROM candidates c GROUP BY project_id
), candidate_counts AS (
    SELECT project_id, count(*) AS candidate_count FROM yields GROUP BY project_id
)
SELECT to_jsonb(h) || jsonb_build_object(
    'candidate_count', coalesce(c.candidate_count,0),
    'candidates', coalesce(d.candidates,'[]'::jsonb))
FROM snapshots h LEFT JOIN detail d USING(project_id) LEFT JOIN candidate_counts c USING(project_id)
ORDER BY h.project_id
