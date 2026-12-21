-- An enrolled worker inventories all local recovery stores after the exact stop.
-- These observations never release source or execution authority.
CREATE TABLE stopped_source_custody (
 sequence BIGSERIAL PRIMARY KEY,
 operation_id UUID NOT NULL UNIQUE,
 attempt_id UUID NOT NULL REFERENCES execution_attempts(attempt_id),
 node_id UUID NOT NULL REFERENCES nodes(id),
 boot_id UUID NOT NULL,
 report JSONB NOT NULL CHECK(octet_length(report::text)<=8192),
 recorded_at_ms BIGINT NOT NULL CHECK(recorded_at_ms>0)
);
CREATE INDEX stopped_source_custody_attempt ON stopped_source_custody(attempt_id,sequence DESC);
CREATE FUNCTION stopped_source_custody_immutable() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
 RAISE EXCEPTION 'immutable stopped source custody';
END $$;
CREATE TRIGGER stopped_source_custody_immutable BEFORE UPDATE OR DELETE ON stopped_source_custody
 FOR EACH ROW EXECUTE FUNCTION stopped_source_custody_immutable();
UPDATE meta SET value='338' WHERE key='state_format_version';
