-- A publication fence of a result that can no longer be in flight because the
-- exact result commit is already published (live 2026-12-16, task 95309e37):
-- an unconsumed publication request, which names no publication operation,
-- or a publication of the same result and head that the published one
-- supersedes. Each resolution is recorded once, as audit evidence, and the
-- fence then ignores that marker. Nothing else is changed: no publication,
-- attempt, claim or request is created, edited or removed. Additive: an
-- older server keeps running on the migrated schema and keeps the fence.
SET LOCAL lock_timeout = '5s';

CREATE TABLE retained_publication_stale_markers (
 marker_id uuid PRIMARY KEY,
 report_id uuid NOT NULL REFERENCES profiled_result_reports(report_id),
 -- No foreign key: host-operation retention must never be held by evidence.
 published_operation_id uuid NOT NULL,
 reason text NOT NULL CHECK (reason IN ('no_publication','superseded_by_published')),
 evidence jsonb NOT NULL CHECK (octet_length(evidence::text) <= 16384),
 recorded_at_ms bigint NOT NULL CHECK (recorded_at_ms > 0)
);
CREATE INDEX retained_publication_stale_marker_report
 ON retained_publication_stale_markers(report_id);
CREATE TRIGGER retained_publication_stale_marker_immutable BEFORE UPDATE OR DELETE ON retained_publication_stale_markers
 FOR EACH ROW EXECUTE FUNCTION delivery_immutable();

SET LOCAL lock_timeout TO DEFAULT;
UPDATE meta SET value='299' WHERE key='state_format_version';
