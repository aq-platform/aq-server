-- A project imported the reviewed PostgreSQL 17 image as version 2 after
-- that name had already been retained for a different boot definition.
-- Never rewrite an old offer or approve a version on a project's behalf.
-- Copy only the affected prebuilt image and leave both versions available.
SET LOCAL lock_timeout = '5s';
SELECT pg_advisory_xact_lock(hashtextextended('aq-inline-artifact-quota-v1',0));
INSERT INTO environment_versions (
    environment_id, version, project_id, template_digest, image, provides,
    platform_text, toolchain, warm, harnesses, recipe_sha256, base_digest,
    admitted_at, recipe_blob_id, merged_at_ms
)
SELECT v.environment_id, '3', v.project_id, v.template_digest, v.image, v.provides,
       v.platform_text, v.toolchain, v.warm, v.harnesses, v.recipe_sha256, v.base_digest,
       v.admitted_at, v.recipe_blob_id, v.merged_at_ms
FROM environment_versions v
WHERE v.environment_id='postgres17-canary' AND v.version='2'
  AND v.project_id IS NOT NULL AND v.recipe_blob_id IS NULL AND v.base_digest IS NULL
  AND v.recipe_sha256 IS NULL AND v.merged_at_ms IS NULL
  AND v.provides ? 'postgres'
  AND v.template_digest='sha256:c98986ae16192f8e74589c8e65b45542dc99c028cb5c0d346ab83377ac1d6629'
  AND v.image ~ '^[^@]+@sha256:[0-9a-f]{64}$' AND split_part(v.image,'@',2)=v.template_digest
  AND EXISTS (
      SELECT FROM project_execution_bindings p WHERE p.project_id=v.project_id
        AND p.binding->'allowed_environments' ? 'postgres17-canary@2'
  )
  AND EXISTS (
      SELECT FROM admission_artifacts a
      WHERE a.body IS NOT NULL AND a.descriptor->>'kind'='definition'
        AND a.descriptor#>>'{artifact,id}'=v.environment_id
        AND a.descriptor#>>'{artifact,version}'='2'
        AND position(convert_to(v.template_digest,'UTF8') IN a.body)=0
  )
  AND NOT EXISTS (
      SELECT FROM admission_artifacts a
      WHERE a.descriptor->>'kind'='definition'
        AND ((a.descriptor#>>'{artifact,id}'=v.environment_id AND a.descriptor#>>'{artifact,version}'='3')
          OR a.descriptor#>>'{artifact,version}' LIKE '%+postgres17-canary@3')
  )
  AND NOT EXISTS (
      SELECT FROM provider_generated_definitions
      WHERE (artifact_id=v.environment_id AND version='3') OR version LIKE '%+postgres17-canary@3'
  )
  AND NOT EXISTS (
      SELECT FROM project_execution_binding_history
      WHERE record#>'{binding,allowed_environments}' ? 'postgres17-canary@3'
  )
  AND NOT EXISTS (
      SELECT FROM project_execution_bindings p
      WHERE (p.project_id<>v.project_id AND p.binding->'allowed_environments' ? 'postgres17-canary@2')
         OR p.binding->'allowed_environments' ?| ARRAY['postgres17-canary', 'postgres17-canary@3']
  )
ON CONFLICT (environment_id,version) DO NOTHING;
SET LOCAL lock_timeout TO DEFAULT;
UPDATE meta SET value='296' WHERE key='state_format_version';
