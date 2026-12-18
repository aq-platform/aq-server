-- Git bundles keep a parent's gitlink but do not own the child objects.
-- A child export has a separate repository-scoped operation and receipt.
CREATE TABLE source_child_pins (
    export_id uuid PRIMARY KEY,
    repository_id uuid NOT NULL,
    binding_generation bigint NOT NULL CHECK(binding_generation > 0),
    commit_oid text NOT NULL CHECK(commit_oid ~ '^[0-9a-f]{40}$'),
    logical_identity text NOT NULL,
    pin_id uuid NOT NULL UNIQUE,
    source_handle uuid NOT NULL,
    export_receipt jsonb,
    release_intent jsonb,
    released_at timestamptz,
    retry_at_ms bigint NOT NULL DEFAULT 0,
    CHECK(released_at IS NULL OR release_intent IS NOT NULL)
);
CREATE UNIQUE INDEX source_child_pins_current ON source_child_pins(repository_id,binding_generation,commit_oid)
    WHERE release_intent IS NULL;

-- A project revision can change while old checkpoints still own the same
-- child. Preserve the observed mapping and tree facts with each parent commit.
CREATE TABLE source_child_dependencies (
    parent_project_id uuid NOT NULL,
    task_id uuid NOT NULL,
    parent_repository_id uuid NOT NULL,
    parent_binding_generation bigint NOT NULL CHECK(parent_binding_generation > 0),
    parent_oid text NOT NULL CHECK(parent_oid ~ '^[0-9a-f]{40}$'),
    path text NOT NULL CHECK(length(path) BETWEEN 1 AND 4096),
    modules_blob_oid text NOT NULL CHECK(modules_blob_oid ~ '^[0-9a-f]{40}$'),
    child_project_id uuid NOT NULL,
    declaration_sha256 text NOT NULL CHECK(declaration_sha256 ~ '^[0-9a-f]{64}$'),
    export_id uuid NOT NULL REFERENCES source_child_pins(export_id),
    PRIMARY KEY(parent_project_id,task_id,parent_repository_id,parent_binding_generation,parent_oid,path)
);
CREATE INDEX source_child_dependencies_export ON source_child_dependencies(export_id);
CREATE INDEX source_child_dependencies_task ON source_child_dependencies(task_id);

UPDATE meta SET value='313' WHERE key='state_format_version';
