-- Work follows the answer revision even if its transient notification is lost.
CREATE TABLE checkpoint_evaluations (
    decision_id uuid REFERENCES question_checkpoints(decision_id) ON DELETE CASCADE,
    answer_revision bigint CHECK(answer_revision > 0),
    task_id uuid NOT NULL,
    state text NOT NULL DEFAULT 'pending'
        CHECK(state IN ('pending', 'dependents', 'settled', 'review', 'delivered', 'continued')),
    PRIMARY KEY (decision_id, answer_revision)
);
CREATE INDEX checkpoint_evaluations_pending ON checkpoint_evaluations(decision_id)
    WHERE state IN ('pending', 'dependents');
CREATE INDEX checkpoint_evaluations_task ON checkpoint_evaluations(task_id);

INSERT INTO checkpoint_evaluations(decision_id,answer_revision,task_id)
SELECT decision_id,decision_revision,task_id FROM question_decisions
JOIN question_checkpoints USING(decision_id) WHERE state='answered';

-- The evidence owners write verified observations against the immutable report
-- pin and commit. The recovery sweep never turns question text into evidence.
CREATE TABLE checkpoint_evidence_receipts (
    receipt_id uuid PRIMARY KEY,
    report_id uuid NOT NULL,
    report_revision text NOT NULL,
    commit_oid text NOT NULL CHECK(commit_oid ~ '^([0-9a-f]{40}|[0-9a-f]{64})$'),
    kind text NOT NULL CHECK(kind IN ('walkthrough', 'ci', 'failure_resolution')),
    passed boolean NOT NULL,
    recorded_at_ms bigint NOT NULL CHECK(recorded_at_ms > 0),
    valid_until_ms bigint,
    failure_id uuid,
    FOREIGN KEY(report_id,report_revision) REFERENCES result_revision_pins(report_id,report_revision),
    CHECK((kind='ci')=(valid_until_ms IS NOT NULL)),
    CHECK(valid_until_ms > recorded_at_ms),
    CHECK((kind='failure_resolution')=(failure_id IS NOT NULL))
);
CREATE INDEX checkpoint_evidence_latest
    ON checkpoint_evidence_receipts(report_id,kind,recorded_at_ms DESC,receipt_id);
-- A new observation and a guarded decision on this attempt serialize.
CREATE FUNCTION checkpoint_evidence_lock_attempt() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    PERFORM a.attempt_id FROM profiled_result_reports r JOIN execution_attempts a USING(attempt_id)
    WHERE r.report_id=NEW.report_id FOR SHARE OF a;
    RETURN NEW;
END $$;
CREATE TRIGGER checkpoint_evidence_lock_attempt BEFORE INSERT ON checkpoint_evidence_receipts
    FOR EACH ROW EXECUTE FUNCTION checkpoint_evidence_lock_attempt();
CREATE TRIGGER immutable_row BEFORE UPDATE OR DELETE ON checkpoint_evidence_receipts
    FOR EACH ROW EXECUTE FUNCTION result_feedback_immutable();

-- A new observation can authorize one ordinary admission for a safely
-- released predecessor. It confers no budget override or worker grant.
CREATE TABLE checkpoint_continuation_requests (
    predecessor uuid PRIMARY KEY REFERENCES execution_attempts(attempt_id),
    operation_id uuid NOT NULL UNIQUE,
    decision_id uuid NOT NULL,
    answer_revision bigint NOT NULL,
    release_id uuid NOT NULL,
    resolution_id uuid NOT NULL REFERENCES checkpoint_evidence_receipts(receipt_id),
    FOREIGN KEY(decision_id,answer_revision) REFERENCES checkpoint_evaluations
);

UPDATE meta SET value='265' WHERE key='state_format_version';
