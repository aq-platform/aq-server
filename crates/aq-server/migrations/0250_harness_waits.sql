ALTER TABLE swarm_waiting ADD COLUMN parked_harnesses TEXT[];
CREATE INDEX swarm_waiting_parked_harnesses ON swarm_waiting USING GIN (parked_harnesses)
    WHERE parked_harnesses IS NOT NULL;

-- Both inventory owners publish here. Enrollment can wake a route as soon as
-- its first inventory commits, and an existing node can wake it with a refresh.
CREATE FUNCTION wake_harness_waits() RETURNS TRIGGER LANGUAGE plpgsql AS $$
DECLARE advertised TEXT[];
BEGIN
    SELECT array_agg(h->>'harness') INTO advertised
    FROM jsonb_array_elements(NEW.snapshot->'harnesses') h
    WHERE h->>'harness' IS NOT NULL;
    IF advertised IS NULL OR NOT EXISTS (
        SELECT 1 FROM nodes WHERE id=NEW.node_id AND revoked_at IS NULL
    ) THEN
        RETURN NEW;
    END IF;

    -- Serialize the wake with the missing-harness read and park. An inventory
    -- that was still uncommitted during that read must see the new wait row.
    PERFORM pg_advisory_xact_lock(hashtextextended('aq-harness-waits-v1',0));
    DELETE FROM swarm_waiting
    WHERE parked_harnesses IS NOT NULL AND parked_harnesses && advertised
      AND (NEW.snapshot->>'expires_at_ms')::bigint > observed_at_ms;
    RETURN NEW;
END $$;

CREATE TRIGGER wake_harness_waits AFTER INSERT OR UPDATE OF snapshot ON intelligence_node_snapshots
    FOR EACH ROW WHEN (jsonb_typeof(NEW.snapshot->'harnesses') = 'array')
    EXECUTE FUNCTION wake_harness_waits();

UPDATE meta SET value='250' WHERE key='state_format_version';
