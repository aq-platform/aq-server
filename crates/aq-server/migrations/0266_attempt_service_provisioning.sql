-- Optional worker evidence about an attempt's requested workspace services
-- (task bd9a1c5e): the `service_provisioning` member of its Started or
-- launch-closure request, for example postgres `unavailable` with reason
-- `required_service_unavailable`. A worker claim shown to supervisors in
-- task.work and attempt history; it grants and proves nothing. The first
-- accepted report of each kind is kept; a replay does not change it.
CREATE TABLE attempt_service_provisioning (
    attempt_id uuid NOT NULL REFERENCES execution_attempts(attempt_id) ON DELETE CASCADE,
    report text NOT NULL CHECK(report IN ('started', 'launch_closure')),
    evidence jsonb NOT NULL
        CHECK(jsonb_typeof(evidence) = 'object' AND jsonb_typeof(evidence->'services') = 'array'),
    recorded_at_ms bigint NOT NULL CHECK(recorded_at_ms > 0),
    PRIMARY KEY (attempt_id, report)
);

UPDATE meta SET value='266' WHERE key='state_format_version';
