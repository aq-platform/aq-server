-- Task 384d1ac2: a retained result held on publish_conflict can be re-leased
-- onto the head the forge branch is at now (`result.publication.re_lease`),
-- once central aq-git verified that the retained head descends from it, and is
-- then published as a fast-forward of that head, never forced. Observed on
-- task 27ccd63b, whose recorded lease named a head the forge branch had left.
-- Additive: two new immutable tables, so an older server keeps running on the
-- migrated schema.
SET LOCAL lock_timeout = '5s';

-- The new lease, committed before Git is called: one per command operation.
CREATE TABLE retained_publication_leases (
 operation_id uuid PRIMARY KEY,
 report_id uuid NOT NULL REFERENCES profiled_result_reports(report_id),
 task_id uuid NOT NULL,
 actor_id uuid NOT NULL,
 lease text NOT NULL CHECK (lease ~ '^[0-9a-f]{40}$'),
 head text NOT NULL CHECK (head ~ '^[0-9a-f]{40}$'),
 request jsonb NOT NULL CHECK (octet_length(request::text) <= 16384),
 created_at timestamptz NOT NULL DEFAULT now(),
 CHECK (lease <> head)
);
CREATE INDEX retained_publication_lease_report ON retained_publication_leases(report_id);
CREATE TRIGGER retained_publication_lease_immutable BEFORE UPDATE OR DELETE ON retained_publication_leases
 FOR EACH ROW EXECUTE FUNCTION delivery_immutable();

-- The fast-forward publication of a recorded lease: the exact retained head
-- is on the forge branch. Read as a publication receipt of the result.
CREATE TABLE retained_publication_lease_receipts (
 operation_id uuid PRIMARY KEY REFERENCES retained_publication_leases(operation_id),
 report_id uuid NOT NULL REFERENCES profiled_result_reports(report_id),
 task_id uuid NOT NULL,
 head text NOT NULL CHECK (head ~ '^[0-9a-f]{40}$'),
 recorded_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX retained_publication_lease_receipt_report ON retained_publication_lease_receipts(report_id);
CREATE INDEX retained_publication_lease_receipt_task ON retained_publication_lease_receipts(task_id);
CREATE TRIGGER retained_publication_lease_receipt_immutable BEFORE UPDATE OR DELETE ON retained_publication_lease_receipts
 FOR EACH ROW EXECUTE FUNCTION delivery_immutable();

SET LOCAL lock_timeout TO DEFAULT;
UPDATE meta SET value='347' WHERE key='state_format_version';
