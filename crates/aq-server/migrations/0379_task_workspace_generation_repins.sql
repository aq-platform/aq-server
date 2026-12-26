-- Record automatic generation re-pins in the same transaction as the pin update.
CREATE TABLE task_workspace_generation_repins (
    repin_id uuid PRIMARY KEY,
    recorded_at_ms bigint NOT NULL,
    home_project_id uuid NOT NULL,
    task_id uuid NOT NULL,
    target_project_id uuid NOT NULL,
    repository_id uuid NOT NULL,
    project_revision bigint NOT NULL,
    previous_binding_generation bigint NOT NULL,
    binding_generation bigint NOT NULL,
    previous_commit_oid text NOT NULL,
    commit_oid text NOT NULL
);

UPDATE meta SET value='379' WHERE key='state_format_version';
