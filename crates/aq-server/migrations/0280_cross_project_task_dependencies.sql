CREATE TABLE cross_project_task_dependencies (
    edge_id UUID PRIMARY KEY,
    subject_project UUID NOT NULL REFERENCES project_execution_bindings(project_id),
    subject_task UUID NOT NULL,
    blocker_project UUID NOT NULL REFERENCES project_execution_bindings(project_id),
    blocker_task UUID NOT NULL,
    added_by UUID NOT NULL,
    resume_held BOOLEAN NOT NULL,
    version BIGINT NOT NULL DEFAULT 1,
    removed_by_operation UUID UNIQUE,
    CHECK (subject_project <> blocker_project),
    CHECK ((version = 1 AND removed_by_operation IS NULL)
        OR (version = 2 AND removed_by_operation IS NOT NULL))
);

CREATE UNIQUE INDEX cross_project_task_dependencies_live_subject
    ON cross_project_task_dependencies(subject_project, subject_task, blocker_project, blocker_task)
    WHERE removed_by_operation IS NULL;
CREATE INDEX cross_project_task_dependencies_live_blocker
    ON cross_project_task_dependencies(blocker_project, blocker_task)
    WHERE removed_by_operation IS NULL;

UPDATE meta SET value='280' WHERE key='state_format_version';
