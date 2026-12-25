-- aq-git refuses every generation but its current one, and an attempt keeps
-- the one it launched with. The newest generation reached from `generation`
-- through changes of Home source approvals alone (0366); any other change
-- records nothing there, so the chain ends and aq-git refuses.
CREATE FUNCTION current_binding_generation(repository UUID, generation BIGINT) RETURNS BIGINT
LANGUAGE sql STABLE STRICT AS $$
    WITH RECURSIVE reached(g) AS (
        SELECT $2
        UNION ALL
        SELECT c.generation FROM reached r JOIN repository_binding_ref_changes c
          ON c.repository_id = $1 AND c.generation = r.g + 1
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

UPDATE meta SET value='368' WHERE key='state_format_version';
