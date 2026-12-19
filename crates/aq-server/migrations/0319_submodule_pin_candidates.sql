-- Git submodules M9b: an authorized parent pin transition A -> C reaches Git
-- history only through aq-git's trusted pin-update candidate. The worker's
-- ordinary transport source keeps A (Git HTTP, artifact import and try refs
-- never accept a pin change). AQ creates the candidate from the original
-- parent commit, that unchanged-pin source (none for a pin-only update) and
-- the one sealed transition. Both identities are kept: the transport source
-- and the checked candidate the protected publication, checks and
-- settlement bind to.
SET LOCAL lock_timeout = '5s';

CREATE TABLE submodule_pin_candidates (
    report_id uuid PRIMARY KEY,
    attempt_id uuid NOT NULL,
    parent_task_id uuid NOT NULL,
    -- The sealed authorization this candidate applies (submodule_pin_updates.operation_id).
    pin_operation_id uuid NOT NULL,
    -- aq-git's candidate.create operation: deterministic for the same
    -- authorization, parent commit and transport source.
    candidate_id uuid NOT NULL,
    -- The aq-git operation retaining the transport source; NULL when the
    -- source is the parent commit itself (pin-only update).
    source_retention_id uuid,
    parent_repository_id uuid NOT NULL,
    parent_binding_generation bigint NOT NULL CHECK(parent_binding_generation > 0),
    parent_commit text NOT NULL CHECK(parent_commit ~ '^[0-9a-f]{40}$'),
    source_head text NOT NULL CHECK(source_head ~ '^[0-9a-f]{40}$'),
    -- The child's completed repo.retain_commit operation for C (the receipt
    -- aq-git checks) and AQ's separate protected delivery proof.
    retention_receipt_id uuid NOT NULL,
    delivery_receipt_id uuid NOT NULL,
    -- The exact pin_update payload sent to aq-git.
    pin_update jsonb NOT NULL CHECK(jsonb_typeof(pin_update) = 'object'),
    candidate_head text CHECK(candidate_head ~ '^[0-9a-f]{40}$'),
    created_at_ms bigint NOT NULL CHECK(created_at_ms >= 0),
    completed_at_ms bigint,
    CHECK((candidate_head IS NULL) = (completed_at_ms IS NULL)),
    CHECK((source_retention_id IS NULL) = (source_head = parent_commit)),
    CHECK(candidate_head IS DISTINCT FROM source_head)
);
CREATE INDEX submodule_pin_candidates_task ON submodule_pin_candidates(parent_task_id);
CREATE INDEX submodule_pin_candidates_attempt ON submodule_pin_candidates(attempt_id);

-- The inputs never change; the candidate head is written once.
CREATE FUNCTION submodule_pin_candidates_immutable() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF (NEW.report_id, NEW.attempt_id, NEW.parent_task_id, NEW.pin_operation_id,
        NEW.candidate_id, NEW.source_retention_id, NEW.parent_repository_id,
        NEW.parent_binding_generation, NEW.parent_commit, NEW.source_head,
        NEW.retention_receipt_id, NEW.delivery_receipt_id, NEW.pin_update, NEW.created_at_ms)
       IS DISTINCT FROM
       (OLD.report_id, OLD.attempt_id, OLD.parent_task_id, OLD.pin_operation_id,
        OLD.candidate_id, OLD.source_retention_id, OLD.parent_repository_id,
        OLD.parent_binding_generation, OLD.parent_commit, OLD.source_head,
        OLD.retention_receipt_id, OLD.delivery_receipt_id, OLD.pin_update, OLD.created_at_ms)
    THEN
        RAISE EXCEPTION 'submodule pin candidate inputs are immutable';
    END IF;
    IF OLD.candidate_head IS NOT NULL
       AND (NEW.candidate_head, NEW.completed_at_ms) IS DISTINCT FROM (OLD.candidate_head, OLD.completed_at_ms)
    THEN
        RAISE EXCEPTION 'a completed submodule pin candidate is immutable';
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER submodule_pin_candidates_immutable BEFORE UPDATE ON submodule_pin_candidates
    FOR EACH ROW EXECUTE FUNCTION submodule_pin_candidates_immutable();

UPDATE meta SET value='319' WHERE key='state_format_version';
