-- A result_ready result whose publication was never dispatched (live 2026-12-06,
-- aq-worker result ef88c769: zero branch.publish operations after 90 minutes) has
-- nothing for result.publication.redispatch to send again. For such a result the
-- owner or the global supervisor's redispatch asks delivery to announce the
-- result again (`aq.work.result_ready` on its next pass), which dispatches its
-- first publication. This records that request so that repeating its operation ID
-- returns the same receipt. Additive: one new immutable table, so an older server
-- keeps running on the migrated schema.
SET LOCAL lock_timeout = '5s';

CREATE TABLE retained_publication_announcements (
 operation_id uuid PRIMARY KEY,
 report_id uuid NOT NULL REFERENCES profiled_result_reports(report_id),
 actor_id uuid NOT NULL,
 request jsonb NOT NULL CHECK (octet_length(request::text) <= 16384),
 created_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX retained_publication_announcement_report ON retained_publication_announcements(report_id);
CREATE TRIGGER retained_publication_announcement_immutable BEFORE UPDATE OR DELETE ON retained_publication_announcements
 FOR EACH ROW EXECUTE FUNCTION delivery_immutable();

SET LOCAL lock_timeout TO DEFAULT;
UPDATE meta SET value='220' WHERE key='state_format_version';
