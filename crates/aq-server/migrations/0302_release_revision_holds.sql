-- Revision changes invalidate scheduling evidence, never authority to retry.
-- Preserve one immutable receipt for each obsolete hold and leave safety,
-- capability and policy assessment to the next ready read / scheduler poll.
CREATE TABLE task_revision_hold_releases (
    comment_id uuid PRIMARY KEY REFERENCES task_holds(comment_id),
    task_id uuid NOT NULL,
    attempt_id uuid NOT NULL REFERENCES execution_attempts(attempt_id),
    project_id uuid NOT NULL,
    project_revision bigint,
    released_at timestamptz NOT NULL DEFAULT now(),
    reason text NOT NULL CHECK (reason='reevaluate_current_settings')
);
CREATE TRIGGER task_revision_hold_releases_no_change BEFORE UPDATE OR DELETE
    ON task_revision_hold_releases FOR EACH ROW EXECUTE FUNCTION owner_gate_audit_immutable();
CREATE TRIGGER task_revision_hold_releases_no_truncate BEFORE TRUNCATE
    ON task_revision_hold_releases FOR EACH STATEMENT EXECUTE FUNCTION owner_gate_audit_immutable();
INSERT INTO task_revision_hold_releases
    (comment_id,task_id,attempt_id,project_id,project_revision,reason)
SELECT h.comment_id,h.task_id,h.attempt_id,h.project_id,b.revision,'reevaluate_current_settings'
FROM task_holds h LEFT JOIN project_execution_bindings b USING(project_id)
WHERE h.reason='replacement_project_revision_changed' AND h.cleared_at IS NULL;
ALTER TABLE task_holds DROP CONSTRAINT task_holds_cleared_by_check;
ALTER TABLE task_holds ADD CONSTRAINT task_holds_cleared_by_check
    CHECK (cleared_by IN ('new_attempt','claim_released','task_closed','owner_override','settings_reevaluation'));
UPDATE task_holds SET cleared_at=now(),cleared_by='settings_reevaluation'
WHERE reason='replacement_project_revision_changed' AND cleared_at IS NULL;
UPDATE task_attempt_recovery SET next_check_at_ms=NULL
WHERE blocker='replacement_project_revision_changed';
-- Offer-publication races used to persist the same settings mismatch as a
-- source readiness reason. These observations also need fresh evaluation.
CREATE TABLE task_revision_refusal_releases (
    task_id uuid PRIMARY KEY,
    project_id uuid NOT NULL,
    refusal jsonb NOT NULL,
    released_at timestamptz NOT NULL DEFAULT now()
);
CREATE TRIGGER task_revision_refusal_releases_no_change BEFORE UPDATE OR DELETE
    ON task_revision_refusal_releases FOR EACH ROW EXECUTE FUNCTION owner_gate_audit_immutable();
CREATE TRIGGER task_revision_refusal_releases_no_truncate BEFORE TRUNCATE
    ON task_revision_refusal_releases FOR EACH STATEMENT EXECUTE FUNCTION owner_gate_audit_immutable();
WITH released AS (
    DELETE FROM task_offer_refusals
    WHERE refusal->>'code'='source_observation'
      AND refusal->>'reason' IN ('binding_changed','policy_changed')
    RETURNING task_id,project_id,refusal
)
INSERT INTO task_revision_refusal_releases(task_id,project_id,refusal)
SELECT task_id,project_id,refusal FROM released;
UPDATE meta SET value='302' WHERE key='state_format_version';
