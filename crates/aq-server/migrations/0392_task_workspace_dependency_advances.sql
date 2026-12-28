-- Each satisfied cross-project dependency that moved a task's approved read
-- share of the dependency's project to that project's current head, recorded
-- in the same transaction as the pin update. One row per dependency, so a
-- share advances once for it.
CREATE TABLE task_workspace_dependency_advances (
    home_project_id uuid NOT NULL,
    task_id uuid NOT NULL,
    target_project_id uuid NOT NULL,
    blocker_task_id uuid NOT NULL,
    edge_id uuid NOT NULL,
    recorded_at_ms bigint NOT NULL CHECK (recorded_at_ms > 0),
    repository_id uuid NOT NULL,
    binding_generation bigint NOT NULL,
    previous_project_revision bigint NOT NULL,
    project_revision bigint NOT NULL,
    previous_commit_oid text NOT NULL,
    commit_oid text NOT NULL,
    -- The merge that delivered the dependency, when AQ delivered it.
    delivered_commit_oid text,
    PRIMARY KEY (home_project_id, task_id, target_project_id, blocker_task_id)
);

UPDATE meta SET value='392' WHERE key='state_format_version';
