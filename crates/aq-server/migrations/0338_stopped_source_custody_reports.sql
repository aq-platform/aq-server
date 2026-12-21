-- The enrolled worker's own statement about local source custody of one of its
-- stopped attempts (`profiled_execution::source_custody`). It is keyed to the
-- original assignment (attempt, assignment generation) and the attempt's
-- recorded stop receipt, authenticated by the node credential and the node's
-- current boot, and recorded once per node operation. The owner's stopped
-- source-loss disposition (`attempt.dispose_source_loss`) requires the newest
-- report to say `absent`; a `present` report sends the attempt to recovery.
-- Nothing here changes the attempt, its stop or its assignment.
SET LOCAL lock_timeout = '5s';
CREATE TABLE profiled_stopped_source_custody (
 node_id UUID NOT NULL REFERENCES nodes(id),
 operation_id UUID NOT NULL,
 attempt_id UUID NOT NULL REFERENCES execution_attempts(attempt_id),
 boot_id UUID NOT NULL,
 assignment_generation BIGINT NOT NULL CHECK(assignment_generation>0),
 stop_receipt_digest TEXT NOT NULL CHECK(stop_receipt_digest ~ '^[0-9a-f]{64}$'),
 local_custody TEXT NOT NULL CHECK(local_custody IN ('absent','present')),
 request_digest TEXT NOT NULL CHECK(octet_length(request_digest) BETWEEN 1 AND 128),
 receipt JSONB NOT NULL
  CHECK(jsonb_typeof(receipt)='object' AND octet_length(receipt::TEXT)<=4096),
 recorded_at_ms BIGINT NOT NULL CHECK(recorded_at_ms>0),
 PRIMARY KEY(node_id,operation_id),
 CHECK(receipt->>'attempt_id'=attempt_id::TEXT),
 CHECK(receipt->>'node_id'=node_id::TEXT),
 CHECK(receipt->>'local_custody'=local_custody)
);
CREATE INDEX profiled_stopped_source_custody_attempt
 ON profiled_stopped_source_custody(attempt_id,recorded_at_ms DESC);
CREATE TRIGGER profiled_stopped_source_custody_immutable
 BEFORE UPDATE OR DELETE ON profiled_stopped_source_custody
 FOR EACH ROW EXECUTE FUNCTION delivery_immutable();
SET LOCAL lock_timeout TO DEFAULT;
UPDATE meta SET value='338' WHERE key='state_format_version';
