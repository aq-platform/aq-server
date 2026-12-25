-- aq-git refuses every generation but its current one, and an attempt keeps
-- the one it launched with. A binding change that only added allowances leaves
-- that attempt valid, so record it and send aq-git the current generation.
-- Any other change records nothing: the chain ends and aq-git refuses.
CREATE TABLE repository_binding_additions (
    repository_id UUID NOT NULL,
    from_generation BIGINT NOT NULL CHECK (from_generation > 0),
    to_generation BIGINT NOT NULL CHECK (to_generation > from_generation),
    PRIMARY KEY (repository_id, from_generation)
);

-- The newest generation reached from `generation` by additions alone.
CREATE FUNCTION current_binding_generation(repository UUID, generation BIGINT) RETURNS BIGINT
LANGUAGE sql STABLE STRICT AS $$
    WITH RECURSIVE reached(g) AS (
        SELECT generation
        UNION
        SELECT a.to_generation FROM reached r JOIN repository_binding_additions a
          ON a.repository_id = repository AND a.from_generation = r.g
    )
    SELECT max(g) FROM reached
$$;

-- `doc` (a delivery target, a retained identity, or a request or receipt that
-- holds them) with each binding generation brought current the same way.
CREATE FUNCTION current_binding_json(doc JSONB) RETURNS JSONB
LANGUAGE plpgsql STABLE STRICT AS $$
DECLARE
    key TEXT;
BEGIN
    IF jsonb_typeof(doc) <> 'object' THEN
        RETURN doc;
    END IF;
    IF jsonb_typeof(doc->'binding_generation') = 'number'
       AND jsonb_typeof(doc->'repository_id') = 'string' THEN
        doc := jsonb_set(doc, '{binding_generation}', to_jsonb(current_binding_generation(
            (doc->>'repository_id')::uuid, (doc->>'binding_generation')::bigint)));
    END IF;
    FOREACH key IN ARRAY ARRAY['git', 'identity', 'target', 'publication_target',
                               'check_target', 'merge_target'] LOOP
        IF jsonb_typeof(doc->key) = 'object' THEN
            doc := jsonb_set(doc, ARRAY[key], current_binding_json(doc->key));
        END IF;
    END LOOP;
    RETURN doc;
END
$$;

-- Additions made before this table existed: the audit names the command, the
-- binding history the generations.
INSERT INTO repository_binding_additions(repository_id, from_generation, to_generation)
SELECT (now.record#>>'{binding,repository_id}')::uuid,
       (was.record#>>'{binding,repository_binding_generation}')::bigint,
       (now.record#>>'{binding,repository_binding_generation}')::bigint
FROM command_audit c
JOIN project_execution_operations o ON o.operation_id = c.operation_id
 AND o.response->>'project_id' = c.project_id::text AND o.response->>'disposition' = 'changed'
JOIN project_execution_binding_history now ON now.project_id = c.project_id
 AND now.revision::text = o.response->>'revision'
JOIN project_execution_binding_history was ON was.project_id = now.project_id
 AND was.revision = now.revision - 1
 AND was.record#>'{binding,repository_id}' = now.record#>'{binding,repository_id}'
WHERE c.command = 'project.binding.refs.add' AND c.decision = 'allow' AND c.target ? 'ref'
  AND (now.record#>>'{binding,repository_binding_generation}')::bigint
      > (was.record#>>'{binding,repository_binding_generation}')::bigint
ON CONFLICT DO NOTHING;
UPDATE meta SET value='366' WHERE key='state_format_version';
