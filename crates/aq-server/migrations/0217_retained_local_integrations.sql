-- Fresh retries of definitively unpublished local results retain their exact
-- implementation as input. Neither the original result nor its source changes.
CREATE TABLE retained_local_integrations (
 operation_id UUID PRIMARY KEY,
 predecessor UUID NOT NULL UNIQUE REFERENCES execution_attempts(attempt_id),
 report_id UUID NOT NULL UNIQUE REFERENCES profiled_result_reports(report_id),
 task_id UUID NOT NULL,
 plan JSONB NOT NULL CHECK(octet_length(plan::text)<=8388608),
 plan_digest TEXT NOT NULL CHECK(plan_digest ~ '^[0-9a-f]{64}$')
);
CREATE TABLE retained_local_integration_attempts (
 operation_id UUID PRIMARY KEY REFERENCES retained_local_integrations(operation_id),
 attempt_id UUID NOT NULL UNIQUE REFERENCES execution_attempts(attempt_id)
);
CREATE FUNCTION retained_local_integration_immutable() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
 RAISE EXCEPTION 'retained local integration evidence is immutable';
END $$;
CREATE TRIGGER retained_local_integrations_no_change BEFORE UPDATE OR DELETE
 ON retained_local_integrations FOR EACH ROW EXECUTE FUNCTION retained_local_integration_immutable();
CREATE TRIGGER retained_local_integration_attempts_no_change BEFORE UPDATE OR DELETE
 ON retained_local_integration_attempts FOR EACH ROW EXECUTE FUNCTION retained_local_integration_immutable();
UPDATE meta SET value='217' WHERE key='state_format_version';
