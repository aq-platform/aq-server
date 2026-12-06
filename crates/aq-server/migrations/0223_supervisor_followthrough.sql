-- The follow-through engine owns its ledger format. A transaction advisory lock
-- serializes reconcilers. Save the ledger before dispatch and after each receipt.
CREATE TABLE supervisor_followthrough (
    singleton boolean PRIMARY KEY CHECK (singleton),
    ledger jsonb NOT NULL,
    next_wake_ms bigint
);

-- Freeze a command's exact payload and approving identity before handing it to
-- the live owner route. The row goes away with the atomic outbox settlement.
CREATE TABLE supervisor_followthrough_commands (
    operation_id uuid PRIMARY KEY,
    owner_id uuid NOT NULL,
    attempt_id uuid NOT NULL,
    publication_operation_id uuid,
    request jsonb NOT NULL
);

-- Bind event retries to this result's actual outbox occurrence.
ALTER TABLE delivery_tasks ADD COLUMN emitted_event_id uuid;
CREATE INDEX playbook_outbox_held_event ON playbook_outbox(event_id) WHERE status='unknown';

CREATE FUNCTION wake_supervisor_followthrough() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    PERFORM pg_notify('supervisor_followthrough', '');
    RETURN NULL;
END;
$$;

CREATE TRIGGER followthrough_result AFTER INSERT OR UPDATE ON profiled_result_heads
    FOR EACH STATEMENT EXECUTE FUNCTION wake_supervisor_followthrough();
CREATE TRIGGER followthrough_pickup AFTER INSERT ON profiled_started_receipts
    FOR EACH STATEMENT EXECUTE FUNCTION wake_supervisor_followthrough();
CREATE TRIGGER followthrough_release AFTER UPDATE OF holds_task ON execution_attempts
    FOR EACH STATEMENT EXECUTE FUNCTION wake_supervisor_followthrough();
CREATE TRIGGER followthrough_decision AFTER INSERT OR UPDATE OR DELETE ON delivery_decisions
    FOR EACH STATEMENT EXECUTE FUNCTION wake_supervisor_followthrough();
CREATE TRIGGER followthrough_publication AFTER INSERT OR UPDATE OF status ON playbook_host_operations
    FOR EACH STATEMENT EXECUTE FUNCTION wake_supervisor_followthrough();
CREATE TRIGGER followthrough_supervisor AFTER UPDATE OF enabled, approved_by ON supervisor_controls
    FOR EACH STATEMENT EXECUTE FUNCTION wake_supervisor_followthrough();
CREATE TRIGGER followthrough_settlement AFTER INSERT OR UPDATE ON profiled_auto_settlements
    FOR EACH STATEMENT EXECUTE FUNCTION wake_supervisor_followthrough();

CREATE TRIGGER followthrough_playbook_event AFTER UPDATE OF status ON playbook_outbox
    FOR EACH ROW WHEN (OLD.status IS DISTINCT FROM NEW.status)
    EXECUTE FUNCTION wake_supervisor_followthrough();
CREATE TRIGGER followthrough_checks AFTER INSERT ON profiled_check_evidence
    FOR EACH STATEMENT EXECUTE FUNCTION wake_supervisor_followthrough();
CREATE TRIGGER followthrough_main AFTER INSERT ON profiled_main_syncs
    FOR EACH STATEMENT EXECUTE FUNCTION wake_supervisor_followthrough();

UPDATE meta SET value='223' WHERE key='state_format_version';
