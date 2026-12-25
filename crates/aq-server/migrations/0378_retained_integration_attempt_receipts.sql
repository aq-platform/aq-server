-- A retained integration attempt's own CI receipt for one exact head, recorded
-- through result.integration.submit before or after it hands in its result.
-- Settlement applies it only to that attempt's result at the same assignment
-- generation and retained head, while the receipt's integration is current.
-- It grants no human phase approval. The first receipt for a head is final.
CREATE TABLE retained_integration_attempt_receipts (
 attempt_id UUID NOT NULL REFERENCES execution_attempts(attempt_id),
 head TEXT NOT NULL CHECK(head ~ '^[0-9a-f]{40}$'),
 assignment_generation BIGINT NOT NULL CHECK(assignment_generation>0),
 integration_operation UUID NOT NULL REFERENCES retained_local_integrations(operation_id),
 operation_id UUID NOT NULL UNIQUE,
 verdict TEXT NOT NULL CHECK(verdict IN ('passed','failed')),
 commands JSONB NOT NULL CHECK(jsonb_typeof(commands)='array' AND octet_length(commands::text)<=16384),
 recorded_at_ms BIGINT NOT NULL CHECK(recorded_at_ms>0),
 PRIMARY KEY(attempt_id,head)
);
CREATE INDEX retained_integration_attempt_receipts_integration
 ON retained_integration_attempt_receipts(integration_operation);
CREATE TRIGGER retained_integration_attempt_receipts_no_change BEFORE UPDATE OR DELETE
 ON retained_integration_attempt_receipts FOR EACH ROW
 EXECUTE FUNCTION retained_local_integration_immutable();
UPDATE meta SET value='378' WHERE key='state_format_version';
