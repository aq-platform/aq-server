-- SQL staging release and bundle deletion do not release aq-git's transfer ref.
-- Backfill the same durable queue used for future settlements.
SET LOCAL lock_timeout='5s';
LOCK TABLE profiled_source_exports IN SHARE ROW EXCLUSIVE MODE;
CREATE TABLE source_export_retention_releases (
 export_operation_id UUID PRIMARY KEY REFERENCES profiled_source_exports(operation_id),
 retry_at_ms BIGINT NOT NULL DEFAULT 0,
 request JSONB,
 response JSONB,
 released_at TIMESTAMPTZ,
 CHECK ((response IS NULL)=(released_at IS NULL)),
 CHECK (response IS NULL OR request IS NOT NULL)
);
CREATE INDEX source_export_retention_releases_due
 ON source_export_retention_releases(retry_at_ms,export_operation_id)
 WHERE released_at IS NULL;
INSERT INTO source_export_retention_releases(export_operation_id)
 SELECT operation_id FROM profiled_source_exports WHERE state='released';
CREATE FUNCTION journal_source_export_retention_release() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
 INSERT INTO source_export_retention_releases(export_operation_id) VALUES(NEW.operation_id);
 RETURN NEW;
END $$;
CREATE TRIGGER journal_source_export_retention_release AFTER UPDATE ON profiled_source_exports
 FOR EACH ROW WHEN (OLD.state<>'released' AND NEW.state='released')
 EXECUTE FUNCTION journal_source_export_retention_release();
UPDATE meta SET value='312' WHERE key='state_format_version';
