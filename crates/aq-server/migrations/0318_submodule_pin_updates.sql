-- Git submodules M9: child-first parent pin updates. A parent task that is
-- blocked by a writable child task carries one structured request: the parent
-- path, the expected old pin A, the reviewed metadata identity and the child
-- binding. Only the child's verified protected delivery (a merge, squash or
-- landed commit C, read from AQ's own delivery evidence) authorizes A -> C,
-- once. The declaration, task text or a worker never supplies the commit.
SET LOCAL lock_timeout = '5s';

CREATE TABLE submodule_pin_updates (
    parent_task_id uuid PRIMARY KEY,
    parent_project_id uuid NOT NULL,
    parent_repository_id uuid NOT NULL,
    parent_binding_generation bigint NOT NULL CHECK(parent_binding_generation > 0),
    path text NOT NULL CHECK(length(path) BETWEEN 1 AND 4096),
    old_oid text NOT NULL CHECK(old_oid ~ '^[0-9a-f]{40}$'),
    modules_blob_oid text NOT NULL CHECK(modules_blob_oid ~ '^[0-9a-f]{40}$'),
    declaration_sha256 text NOT NULL CHECK(declaration_sha256 ~ '^[0-9a-f]{64}$'),
    mapping_id uuid NOT NULL,
    child_task_id uuid NOT NULL,
    child_project_id uuid NOT NULL,
    child_repository_id uuid NOT NULL,
    child_binding_generation bigint NOT NULL CHECK(child_binding_generation > 0),
    -- The authorized operation identity sealed in every envelope.
    operation_id uuid NOT NULL UNIQUE,
    requested_by uuid NOT NULL,
    requested_at_ms bigint NOT NULL CHECK(requested_at_ms >= 0),
    -- Written exactly once, from verified delivery evidence of the child task.
    delivered_oid text CHECK(delivered_oid ~ '^[0-9a-f]{40}$'),
    delivery_receipt_id uuid,
    delivery_source text CHECK(delivery_source IN ('merge_evidence','independent_delivery')),
    authorized_at_ms bigint,
    -- The latest recoverable failure (cause, source, service, action) and its
    -- last change; an unchanged failure is not recorded again.
    refusal jsonb CHECK(refusal IS NULL OR jsonb_typeof(refusal)='object'),
    refused_at_ms bigint,
    CHECK(parent_task_id <> child_task_id),
    CHECK(parent_project_id <> child_project_id),
    CHECK(parent_repository_id <> child_repository_id),
    CHECK((delivered_oid IS NULL) = (delivery_receipt_id IS NULL)
      AND (delivered_oid IS NULL) = (delivery_source IS NULL)
      AND (delivered_oid IS NULL) = (authorized_at_ms IS NULL)),
    CHECK(delivered_oid IS DISTINCT FROM old_oid),
    CHECK((refusal IS NULL) = (refused_at_ms IS NULL))
);
CREATE INDEX submodule_pin_updates_child_task ON submodule_pin_updates(child_task_id);

-- The request and an authorization, once written, never change.
CREATE FUNCTION submodule_pin_updates_immutable() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF (NEW.parent_task_id, NEW.parent_project_id, NEW.parent_repository_id,
        NEW.parent_binding_generation, NEW.path, NEW.old_oid, NEW.modules_blob_oid,
        NEW.declaration_sha256, NEW.mapping_id, NEW.child_task_id, NEW.child_project_id,
        NEW.child_repository_id, NEW.child_binding_generation, NEW.operation_id,
        NEW.requested_by, NEW.requested_at_ms)
       IS DISTINCT FROM
       (OLD.parent_task_id, OLD.parent_project_id, OLD.parent_repository_id,
        OLD.parent_binding_generation, OLD.path, OLD.old_oid, OLD.modules_blob_oid,
        OLD.declaration_sha256, OLD.mapping_id, OLD.child_task_id, OLD.child_project_id,
        OLD.child_repository_id, OLD.child_binding_generation, OLD.operation_id,
        OLD.requested_by, OLD.requested_at_ms)
    THEN
        RAISE EXCEPTION 'submodule pin update requests are immutable';
    END IF;
    IF OLD.delivered_oid IS NOT NULL
       AND (NEW.delivered_oid, NEW.delivery_receipt_id, NEW.delivery_source, NEW.authorized_at_ms)
           IS DISTINCT FROM
           (OLD.delivered_oid, OLD.delivery_receipt_id, OLD.delivery_source, OLD.authorized_at_ms)
    THEN
        RAISE EXCEPTION 'an authorized submodule pin update is immutable';
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER submodule_pin_updates_immutable BEFORE UPDATE ON submodule_pin_updates
    FOR EACH ROW EXECUTE FUNCTION submodule_pin_updates_immutable();

-- A standing child source mounted at the authorized delivered commit C while
-- the parent tree still records the old pin (gitlink_oid).
ALTER TABLE task_workspace_submodule_sources
    ADD COLUMN delivered_oid text CHECK(delivered_oid ~ '^[0-9a-f]{40}$'),
    ADD CHECK(delivered_oid IS DISTINCT FROM gitlink_oid);

-- A parent commit owns the exact child it records ('gitlink') and, during an
-- authorized transition, the delivered child commit it will record next
-- ('delivered'). Both receipts are kept while either revision can be restored.
ALTER TABLE source_child_dependencies
    ADD COLUMN role text NOT NULL DEFAULT 'gitlink' CHECK(role IN ('gitlink','delivered')),
    DROP CONSTRAINT source_child_dependencies_pkey,
    ADD PRIMARY KEY(parent_project_id,task_id,parent_repository_id,parent_binding_generation,parent_oid,path,role);

UPDATE meta SET value='318' WHERE key='state_format_version';
