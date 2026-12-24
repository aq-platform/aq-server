-- The authenticated global supervisor's explicit, fenced recovery decision.
-- Lost-attempt and replacement receipts remain the per-attempt release proof.
CREATE TABLE dead_node_release_receipts (
 operation_id UUID PRIMARY KEY,
 actor_id UUID NOT NULL,
 machine TEXT NOT NULL,
 evidence JSONB NOT NULL CHECK (jsonb_typeof(evidence) = 'object'),
 released_attempts UUID[] NOT NULL,
 recorded_at TIMESTAMPTZ NOT NULL
);
CREATE FUNCTION dead_node_release_receipt_immutable() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
 RAISE EXCEPTION 'immutable dead node release receipt' USING ERRCODE='23514';
END $$;
CREATE TRIGGER dead_node_release_receipt_immutable BEFORE UPDATE OR DELETE ON dead_node_release_receipts
 FOR EACH ROW EXECUTE FUNCTION dead_node_release_receipt_immutable();
UPDATE meta SET value='355' WHERE key='state_format_version';
