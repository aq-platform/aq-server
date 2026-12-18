-- Git submodules M7: an owner binds one literal parent path and the reviewed
-- .gitmodules declaration identity to a registered child project, repository
-- and binding generation. The mapping is configuration only: the child's
-- binding must still grant workspace.share.read (or write) to the parent.
-- A declared URL never authorizes access or network activity.
CREATE TABLE project_submodule_mappings (
    mapping_id uuid PRIMARY KEY,
    parent_project_id uuid NOT NULL REFERENCES project_execution_bindings(project_id) ON DELETE CASCADE,
    path text NOT NULL CHECK(length(path) BETWEEN 1 AND 4096),
    declaration_sha256 text NOT NULL CHECK(declaration_sha256 ~ '^[0-9a-f]{64}$'),
    child_project_id uuid NOT NULL REFERENCES project_execution_bindings(project_id) ON DELETE CASCADE,
    child_repository_id uuid NOT NULL,
    child_binding_generation bigint NOT NULL CHECK(child_binding_generation > 0),
    configured_by uuid REFERENCES users(id),
    configured_at_ms bigint NOT NULL CHECK(configured_at_ms >= 0),
    UNIQUE(parent_project_id, path),
    UNIQUE(parent_project_id, child_project_id),
    UNIQUE(parent_project_id, child_repository_id),
    CHECK(parent_project_id <> child_project_id)
);
CREATE INDEX project_submodule_mappings_child ON project_submodule_mappings(child_project_id);
-- A standing child source of one task, derived from a mapping and the exact
-- gitlink of the parent commit. The task source row it qualifies keeps the
-- ordinary approved read-only shape, so grants, fences and resume reuse it.
CREATE TABLE task_workspace_submodule_sources (
    home_project_id uuid NOT NULL,
    task_id uuid NOT NULL,
    target_project_id uuid NOT NULL,
    -- Removing a mapping first removes its derived task sources (no cascade).
    mapping_id uuid NOT NULL REFERENCES project_submodule_mappings(mapping_id),
    parent_commit text NOT NULL CHECK(parent_commit ~ '^[0-9a-f]{40}$'),
    gitlink_oid text NOT NULL CHECK(gitlink_oid ~ '^[0-9a-f]{40}$'),
    PRIMARY KEY(home_project_id, task_id, target_project_id),
    FOREIGN KEY(home_project_id, task_id, target_project_id)
        REFERENCES task_workspace_sources(home_project_id, task_id, target_project_id) ON DELETE CASCADE
);
CREATE INDEX task_workspace_submodule_sources_mapping ON task_workspace_submodule_sources(mapping_id);
UPDATE meta SET value='307' WHERE key='state_format_version';
