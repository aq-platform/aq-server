-- Task d5ea8d9f: a retained result whose pull request was opened and merged
-- outside delivery (its dispatch lost; live: aq-git PR 32, aq-playbooks PR 22).
-- The owner or the result's project supervisor runs `result.delivery.merged`;
-- AQ verifies the merge against the exact retained identity and records it
-- once per result in delivery_merge_evidence, under the same operation ID as
-- this immutable receipt. The delivery playbook replays against it and still
-- decides work.complete. Additive: an older server keeps running.
SET LOCAL lock_timeout = '5s';

CREATE TABLE delivery_external_merges (
 operation_id uuid PRIMARY KEY REFERENCES delivery_merge_evidence(operation_id),
 report_id uuid NOT NULL UNIQUE REFERENCES profiled_result_reports(report_id),
 task_id uuid NOT NULL,
 attempt_id uuid NOT NULL,
 actor_id uuid NOT NULL,
 receipt jsonb NOT NULL CHECK (octet_length(receipt::text) <= 16384),
 created_at timestamptz NOT NULL DEFAULT now()
);
CREATE TRIGGER delivery_external_merge_immutable BEFORE UPDATE OR DELETE ON delivery_external_merges
 FOR EACH ROW EXECUTE FUNCTION delivery_immutable();

SET LOCAL lock_timeout TO DEFAULT;
UPDATE meta SET value='228' WHERE key='state_format_version';
