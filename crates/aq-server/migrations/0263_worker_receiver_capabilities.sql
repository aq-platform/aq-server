ALTER TABLE worker_diagnostic_receivers
    ADD COLUMN receiver_id text NOT NULL DEFAULT 'legacy',
    DROP COLUMN features_at_ms,
    DROP CONSTRAINT worker_diagnostic_receivers_pkey,
    ADD PRIMARY KEY (node_id, receiver_id);

-- Preserve the legacy v2 typed checks. Installer and restart require a fresh
-- poll from an explicitly hosted receiver because the old list combined receivers.
UPDATE worker_diagnostic_receivers
    SET features=CASE WHEN version=2 THEN
        '["held_slot_diagnosis_v1"]'::jsonb
        || CASE WHEN features ? 'receipt_recovery_v1' THEN '["receipt_recovery_v1"]'::jsonb ELSE '[]'::jsonb END
        || CASE WHEN features ? 'receipt_recovery_cached_v1' THEN '["receipt_recovery_cached_v1"]'::jsonb ELSE '[]'::jsonb END
        ELSE '[]'::jsonb END;
ALTER TABLE worker_diagnostic_receivers ALTER COLUMN features SET NOT NULL;

ALTER TABLE worker_diagnostic_jobs
    ADD COLUMN receiver_id text,
    DROP CONSTRAINT worker_diagnostic_jobs_kind_check,
    ADD CONSTRAINT worker_diagnostic_jobs_kind_check
        CHECK (kind IN ('sandbox_startup_v1','receiver_update_v1','service_restart_v1','slot_release_v1'));

UPDATE worker_diagnostic_jobs SET receiver_id='legacy' WHERE status<>'queued';

-- An update dispatched before this migration has no verified claimant. Do
-- not redispatch a possibly running installer or accept an unscoped result.
UPDATE worker_diagnostic_jobs SET status='completed', receiver_id=NULL,
    result='{"ok":false,"phase":"dispatch","error":"receiver_unverified"}',
    updated_at_ms=(extract(epoch FROM now()) * 1000)::bigint
    WHERE kind='receiver_update_v1' AND status='running';

ALTER TABLE held_slot_diagnostics ADD COLUMN receiver_id text;
UPDATE held_slot_diagnostics SET receiver_id='legacy' WHERE dispatched_at_ms IS NOT NULL;

UPDATE meta SET value='263' WHERE key='state_format_version';
