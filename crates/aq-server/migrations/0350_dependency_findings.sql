CREATE TABLE task_dependency_findings (
    finding_id UUID PRIMARY KEY,
    workspace_id UUID NOT NULL,
    project_id UUID NOT NULL,
    task_id UUID NOT NULL,
    finding JSONB NOT NULL,
    reported_at_ms BIGINT NOT NULL,
    project_message_id UUID,
    global_message_id UUID,
    graph_operation_id UUID
);

CREATE TABLE task_dependency_finding_attempts (
    finding_id UUID NOT NULL REFERENCES task_dependency_findings(finding_id),
    attempt_id UUID NOT NULL,
    PRIMARY KEY (finding_id, attempt_id)
);

CREATE INDEX task_dependency_finding_attempt ON task_dependency_finding_attempts(attempt_id);
CREATE INDEX task_dependency_findings_unsent ON task_dependency_findings(reported_at_ms, finding_id)
    WHERE graph_operation_id IS NULL AND global_message_id IS NULL;

ALTER TABLE dashboard_graph_intents ADD COLUMN dependency_finding_id UUID
    REFERENCES task_dependency_findings(finding_id);

-- Graph's cross-workspace dependency API has no description field.
CREATE TABLE cross_project_dependency_reasons (
    edge_id UUID PRIMARY KEY,
    why TEXT NOT NULL CHECK (length(trim(why)) > 0)
);

<<<<<<<< HEAD:crates/aq-server/migrations/0350_dependency_findings.sql
UPDATE meta SET value='350' WHERE key='state_format_version';
========
UPDATE meta SET value='362' WHERE key='state_format_version';
>>>>>>>> refs/remotes/central/main:crates/aq-server/migrations/0362_dependency_findings.sql
