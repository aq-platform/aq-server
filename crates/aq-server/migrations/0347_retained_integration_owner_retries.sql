-- Each reasoned owner override permits one replacement in the retained integration.
-- Preserve the original binding and all subsequent consumption receipts.
CREATE TABLE retained_local_integration_retry_attempts (
 operation_id UUID PRIMARY KEY REFERENCES task_limit_overrides(operation_id),
 integration_operation UUID NOT NULL REFERENCES retained_local_integrations(operation_id),
 predecessor UUID NOT NULL UNIQUE REFERENCES execution_attempts(attempt_id),
 attempt_id UUID NOT NULL UNIQUE REFERENCES execution_attempts(attempt_id)
);
CREATE INDEX retained_local_integration_retry_attempts_integration
 ON retained_local_integration_retry_attempts(integration_operation);
CREATE TRIGGER retained_local_integration_retry_attempts_no_change BEFORE UPDATE OR DELETE
 ON retained_local_integration_retry_attempts FOR EACH ROW
 EXECUTE FUNCTION retained_local_integration_immutable();
UPDATE meta SET value='347' WHERE key='state_format_version';
