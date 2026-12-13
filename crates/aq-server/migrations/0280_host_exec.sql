-- Durable reservation and replay for host execution. A reserved operation
-- never runs again, even when a server or the host disappears mid-command.
CREATE TABLE host_exec_operations (
    operation_id uuid PRIMARY KEY,
    actor_id uuid NOT NULL,
    request_digest text NOT NULL,
    expires_at timestamptz NOT NULL DEFAULT (clock_timestamp() + interval '2 minutes'),
    cancel_requested boolean NOT NULL DEFAULT false,
    result jsonb
);

CREATE INDEX host_exec_open ON host_exec_operations (expires_at) WHERE result IS NULL;
CREATE INDEX command_audit_host_exec ON command_audit (operation_id)
    WHERE command = 'host.exec';

-- A disable invalidates already admitted calls even if the owner immediately
-- re-enables the setting. Admission locks the same Settings row for share.
CREATE FUNCTION cancel_host_exec_on_disable() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF OLD.supervisor->>'host_exec_enabled' = '1'
        AND NEW.supervisor->>'host_exec_enabled' IS DISTINCT FROM '1' THEN
        UPDATE host_exec_operations SET cancel_requested = true
        WHERE result IS NULL AND NOT cancel_requested;
    END IF;
    RETURN NEW;
END;
$$;

CREATE TRIGGER role_settings_cancel_host_exec AFTER UPDATE OF supervisor ON role_settings
    FOR EACH ROW EXECUTE FUNCTION cancel_host_exec_on_disable();

UPDATE meta SET value='280' WHERE key='state_format_version';
