-- Project immutable, already-recorded report claims and their supplemental
-- feedback in one snapshot. Exact revision reads retain the full owner validator.
WITH selected AS MATERIALIZED (
 SELECT p.*, a.version AS aggregate_version, l.execution_spec AS spec,
  convert_from(r.report_bytes,'UTF8')::jsonb AS report,
  COALESCE(f.following,false) AS following,
  current.report_revision AS current_revision,
  CASE WHEN parent.report_id IS NULL THEN '[]'::jsonb ELSE
   jsonb_build_array(jsonb_build_object('result_id',parent.result_id,'revision',parent.report_revision)) END AS parents
 FROM result_revision_pins p
 JOIN profiled_result_reports r USING(report_id)
 JOIN profiled_launches l ON l.attempt_id=r.attempt_id
 JOIN result_aggregates a ON a.result_id=p.result_id
 LEFT JOIN result_follows f ON f.result_id=p.result_id AND f.actor_id=$2
 LEFT JOIN result_revision_pins parent ON parent.report_id=r.supersedes
 JOIN LATERAL (SELECT c.report_revision FROM result_revision_pins c
  WHERE c.result_id=p.result_id AND NOT EXISTS(
   SELECT 1 FROM profiled_result_reports n WHERE n.supersedes=c.report_id)) current ON true
 WHERE p.report_id=ANY($1)
), inputs AS MATERIALIZED (
 SELECT s.*,
  COALESCE((SELECT jsonb_agg(jsonb_build_object('id',m.operation_id,'digest',m.input_digest,
    'capture',m.capture,'kind',m.rendering_policy) ORDER BY m.operation_id)
   FROM result_media_intents m WHERE m.report_id=s.report_id AND m.report_revision=s.report_revision
    AND m.state='retained' AND m.cleanup_state='none' AND m.withheld_at_ms IS NULL
    AND m.retain_until_ms>$3),'[]'::jsonb) AS artifacts,
  COALESCE((SELECT jsonb_agg(t.id ORDER BY t.id) FROM result_threads t
   WHERE t.state='resolved' AND t.follow_up_report=s.report_id AND t.follow_up_revision=s.report_revision),'[]'::jsonb) AS addressed,
  (EXISTS(SELECT 1 FROM result_threads t JOIN result_revision_pins p USING(report_id)
    WHERE p.result_id=s.result_id AND t.state='open') OR
   EXISTS(SELECT 1 FROM review_subjects r JOIN human_decision_requests d USING(subject_digest)
    WHERE r.report_id=s.report_id AND d.state='pending' AND d.expires_at_ms>$3)) AS unresolved,
  (SELECT jsonb_build_object('headline',h.headline,'summary',h.summary,'demo_url',h.demo_url,
    'media',COALESCE((SELECT jsonb_agg(convert_from(m.receipt_bytes,'UTF8')::jsonb ORDER BY m.operation_id)
     FROM result_media_intents m WHERE m.report_id=s.report_id AND m.state='retained'),'[]'::jsonb))
   FROM result_presentations h WHERE h.report_id=s.report_id) AS presentation
 FROM selected s
), evidence AS MATERIALIZED (
 SELECT i.*, COALESCE((SELECT jsonb_agg(jsonb_build_object(
   'requirement_id',r->>'id','policy_revision',r->>'policy_revision','required',(r->>'required')::boolean,
   'state',CASE WHEN w.operation_id IS NOT NULL THEN 'waived'
    WHEN jsonb_array_length(matches.ids)>=(r->>'count')::integer THEN 'retained'
    WHEN (r->>'required')::boolean THEN 'missing' ELSE 'optional' END,
   'artifact_ids',matches.ids,'waiver_id',w.operation_id) ORDER BY ord)
  FROM jsonb_array_elements(i.capture_policy->'requirements') WITH ORDINALITY req(r,ord)
  LEFT JOIN result_evidence_waivers w ON w.report_id=i.report_id AND w.report_revision=i.report_revision
   AND w.requirement_id=r->>'id' AND w.policy_revision=r->>'policy_revision'
  CROSS JOIN LATERAL (SELECT COALESCE(jsonb_agg(a->'id' ORDER BY a->>'id'),'[]'::jsonb) AS ids
   FROM jsonb_array_elements(i.artifacts) a
   WHERE a->>'kind'=CASE r->>'kind' WHEN 'image' THEN 'aq.png.rgba8-srgb-v1' WHEN 'video' THEN 'aq.mp4.passthrough-v1' END
    AND a#>'{capture,scenario}'=r->'scenario' AND a#>'{capture,environment}'=r->'environment'
    AND a#>'{capture,viewport}'=r->'viewport'
    AND a#>'{capture,claimed_source}'=i.spec#>'{source,resolved_object}') matches),'[]'::jsonb) AS requirements
 FROM inputs i
), observed AS MATERIALIZED (
 SELECT e.*, jsonb_build_object('requirements',requirements,'satisfied',NOT EXISTS(
  SELECT 1 FROM jsonb_array_elements(requirements) r
  WHERE (r->>'required')::boolean AND r->>'state' NOT IN ('waived','retained'))) AS evaluation
 FROM evidence e
), snapshots AS MATERIALIZED (
 SELECT o.*, jsonb_build_object('evidence',evaluation,'unresolved_review',unresolved,
  'addressed_feedback',addressed,'artifacts',COALESCE((SELECT jsonb_agg(a->'id')
   FROM jsonb_array_elements(artifacts) a),'[]'::jsonb)) AS observation
 FROM observed o
), assessed AS (
 UPDATE result_assessments a SET version=a.version+CASE
  WHEN a.observed_state IS NOT NULL AND a.observed_state IS DISTINCT FROM s.observation THEN 1 ELSE 0 END,
  observed_state=s.observation FROM snapshots s WHERE a.report_id=s.report_id
 RETURNING a.report_id,a.version
)
SELECT s.report_id,jsonb_build_object(
 'presentation',presentation,'feedback_read_version','results-feedback-1.1','follow_up_submission',jsonb_build_object('state','unsupported'),
 'result',jsonb_build_object('directly_following',following,'id',result_id,'version',aggregate_version::text,
  'project_id',project_id,'task_id',task_id,'current_revision',current_revision),
 'revision',jsonb_build_object('report_id',s.report_id,'revision',report_revision,
  'attempt_id',report#>'{binding,attempt_id}',
  'source',jsonb_build_object('repository_id',spec#>'{source,repository_id}','base',spec#>'{source,resolved_object}'),
  'summary',report->'conclusion','process_outcome',report->'outcome','submitted_at_ms',submitted_at_ms,
  'parent_results',parents,'capture_policy',capture_policy,'artifacts','[]'::jsonb,'check_refs','[]'::jsonb,
  'evidence_refs',report->'source_receipt_ids','addressed_feedback',addressed),
 'assessment',jsonb_build_object('version',a.version::text,'result_revision',report_revision,'evidence',evaluation,
  'artifacts',COALESCE((SELECT jsonb_agg(jsonb_build_object('artifact_id',m->'id','digest',m->'digest'))
   FROM jsonb_array_elements(artifacts) m),'[]'::jsonb),
  'acceptance','unreviewed','observed_at_ms',$3::bigint,'unresolved_review',unresolved)) AS detail
FROM snapshots s JOIN assessed a ON a.report_id=s.report_id
ORDER BY array_position($1,s.report_id)
