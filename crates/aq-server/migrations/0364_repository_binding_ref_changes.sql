-- Repository binding generations that only changed Home source approvals
-- (project.binding.refs.add and refs.remove copy the aq-git binding unchanged
-- except for allowed_refs). A result admitted under an older generation keeps
-- its publication target across these generations. Any other binding change
-- (a branch change, another remote, credentials or object format) records no
-- row and still refuses such a result.
CREATE TABLE repository_binding_ref_changes (
    repository_id UUID NOT NULL,
    generation BIGINT NOT NULL CHECK (generation > 1),
    project_id UUID NOT NULL,
    operation_id UUID NOT NULL,
    recorded_at_ms BIGINT NOT NULL CHECK (recorded_at_ms > 0),
    PRIMARY KEY (repository_id, generation)
);
-- Approvals committed before this table existed. Only the source approval
-- receipt has allowed_refs and allowed_targets (a branch change's receipt names
-- its branch). It names the project revision it committed, which differs from
-- the revision before it only in the repository binding generation: one step
-- for an approval, two for a missing branch whose approval was restored.
INSERT INTO repository_binding_ref_changes(repository_id,generation,project_id,operation_id,recorded_at_ms)
SELECT DISTINCT ON (after.record#>>'{binding,repository_id}', g)
       (after.record#>>'{binding,repository_id}')::uuid, g, after.project_id,
       (o.response->>'operation_id')::uuid, GREATEST(after.created_at_ms, 1)
FROM project_execution_operations o
JOIN project_execution_binding_history after
  ON after.project_id::text=o.response->>'project_id'
 AND after.revision::text=o.response->>'revision'
JOIN project_execution_binding_history before
  ON before.project_id=after.project_id AND before.revision=after.revision-1
CROSS JOIN LATERAL generate_series(
    (before.record#>>'{binding,repository_binding_generation}')::bigint+1,
    (after.record#>>'{binding,repository_binding_generation}')::bigint) g
WHERE o.response ?& ARRAY['operation_id','project_id','revision','repository_binding_generation',
                          'allowed_refs','allowed_targets','disposition']
  AND NOT o.response ? 'branch'
  AND o.response->>'disposition' IN ('changed','refused')
  AND o.response->>'operation_id' ~ '^[0-9a-f-]{36}$'
  AND o.response->>'repository_binding_generation'=after.record#>>'{binding,repository_binding_generation}'
  AND after.record#>>'{binding,repository_id}'=before.record#>>'{binding,repository_id}'
  AND after.record#>'{binding,publication}' IS NOT DISTINCT FROM before.record#>'{binding,publication}'
  AND jsonb_typeof(before.record#>'{binding,repository_binding_generation}')='number'
  AND jsonb_typeof(after.record#>'{binding,repository_binding_generation}')='number'
  AND (after.record#>>'{binding,repository_binding_generation}')::bigint
      - (before.record#>>'{binding,repository_binding_generation}')::bigint BETWEEN 1 AND 2
ORDER BY after.record#>>'{binding,repository_id}', g, after.revision
ON CONFLICT DO NOTHING;
UPDATE meta SET value='364' WHERE key='state_format_version';
