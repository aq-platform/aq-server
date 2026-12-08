-- An available slot has no hold timestamp. Dispatch still requires a scoped
-- assignment and an identified receiver, and rechecks the claim on receipt.
SET LOCAL lock_timeout = '5s';
ALTER TABLE held_slot_diagnostics DROP CONSTRAINT held_slot_diagnostics_check,
    ADD CONSTRAINT held_slot_diagnostics_dispatch_scope CHECK (
        unavailable_reason IS NOT NULL OR (receiver_boot_id IS NOT NULL AND project_id IS NOT NULL)
    );
RESET lock_timeout;
UPDATE meta SET value='252' WHERE key='state_format_version';
