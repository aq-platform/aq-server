-- Task 98fd1031: a supervised decision that independent acceptance evidence
-- on protected main fulfills the task of a stopped attempt that still holds
-- it, whatever that attempt's own outcome was. The original report, its
-- outcome and its retained source keep their own identities; this row is the
-- attempt's disposition (superseded by the independent delivery). It is
-- recorded in the same transaction as the prepared Graph completion, and the
-- attempt keeps its claim until that completion's validated receipt releases
-- it, so no replacement dispatch window opens in between.
SET LOCAL lock_timeout = '5s';
CREATE TABLE independent_delivery_decisions (
    report_id uuid PRIMARY KEY REFERENCES profiled_result_reports(report_id),
    attempt_id uuid NOT NULL UNIQUE REFERENCES execution_attempts(attempt_id),
    task_id uuid NOT NULL,
    operation_id uuid NOT NULL UNIQUE,
    repository_id uuid NOT NULL,
    binding_generation bigint NOT NULL CHECK (binding_generation > 0),
    delivered_head text NOT NULL CHECK (delivered_head ~ '^[0-9a-f]{40}$'),
    published_head text NOT NULL CHECK (published_head ~ '^[0-9a-f]{40}$'),
    request_digest text NOT NULL CHECK (request_digest ~ '^[0-9a-f]{64}$'),
    receipt jsonb NOT NULL CHECK (octet_length(receipt::text) <= 65536),
    recorded_at_ms bigint NOT NULL CHECK (recorded_at_ms > 0)
);
CREATE INDEX independent_delivery_decision_task
    ON independent_delivery_decisions(task_id,repository_id,binding_generation);
CREATE TRIGGER independent_delivery_decision_immutable
    BEFORE UPDATE OR DELETE ON independent_delivery_decisions
    FOR EACH ROW EXECUTE FUNCTION delivery_immutable();
CREATE TRIGGER independent_delivery_decision_no_truncate
    BEFORE TRUNCATE ON independent_delivery_decisions
    FOR EACH STATEMENT EXECUTE FUNCTION delivery_immutable();
SET LOCAL lock_timeout TO DEFAULT;
UPDATE meta SET value='244' WHERE key='state_format_version';
