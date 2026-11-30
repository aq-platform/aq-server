-- A retained-result publication whose dispatch never landed may be sent again,
-- once, as the same exact commit under the same lease (live 2026-11-30, museum
-- M02: 403 refusals in 14 h). Two causes: the host proved the dispatch did not
-- land (its aq-git journal is terminal and the forge branch still equals the
-- lease), or an owner or the global supervisor authorized it
-- (`result.publication.redispatch`). Additive: two new immutable tables and an
-- index, so an older server keeps running on the migrated schema.
SET LOCAL lock_timeout = '5s';

-- An owner's authorization to send the publication again, bound to the
-- dispatch it replaces. Consumed by at most one re-dispatch.
CREATE TABLE retained_publication_redispatch_requests (
 operation_id uuid PRIMARY KEY,
 report_id uuid NOT NULL REFERENCES profiled_result_reports(report_id),
 publication_operation_id uuid NOT NULL UNIQUE REFERENCES playbook_host_operations(operation_id),
 actor_id uuid NOT NULL,
 request jsonb NOT NULL,
 created_at timestamptz NOT NULL DEFAULT now()
);
CREATE TRIGGER retained_publication_redispatch_request_immutable BEFORE UPDATE OR DELETE ON retained_publication_redispatch_requests
 FOR EACH ROW EXECUTE FUNCTION delivery_immutable();

-- One re-dispatch per replaced dispatch, committed before Git is called. The
-- dispatches of one result form a chain from retained_publication_dispatches.
CREATE TABLE retained_publication_redispatches (
 operation_id uuid PRIMARY KEY REFERENCES playbook_host_operations(operation_id),
 report_id uuid NOT NULL REFERENCES profiled_result_reports(report_id),
 previous_operation_id uuid NOT NULL UNIQUE REFERENCES playbook_host_operations(operation_id),
 cause text NOT NULL CHECK (cause IN ('not_landed','operator')),
 authorization_id uuid UNIQUE REFERENCES retained_publication_redispatch_requests(operation_id),
 evidence jsonb NOT NULL CHECK (octet_length(evidence::text) <= 16384),
 created_at timestamptz NOT NULL DEFAULT now(),
 CHECK ((cause='operator') = (authorization_id IS NOT NULL))
);
CREATE INDEX retained_publication_redispatch_report ON retained_publication_redispatches(report_id);
CREATE TRIGGER retained_publication_redispatch_immutable BEFORE UPDATE OR DELETE ON retained_publication_redispatches
 FOR EACH ROW EXECUTE FUNCTION delivery_immutable();

-- The host counts its own observations of one dispatch to bound identical refusals.
CREATE INDEX retained_publication_recovery_request_publication
 ON retained_publication_recovery_requests(publication_operation_id);

SET LOCAL lock_timeout TO DEFAULT;
UPDATE meta SET value='212' WHERE key='state_format_version';
