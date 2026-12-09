ALTER TABLE worker_diagnostic_receivers
    ADD COLUMN receiver_id text NOT NULL DEFAULT 'legacy',
    ADD COLUMN features text[] NOT NULL DEFAULT '{}',
    DROP CONSTRAINT worker_diagnostic_receivers_pkey,
    ADD PRIMARY KEY (node_id, receiver_id);

UPDATE worker_diagnostic_receivers SET features = ARRAY['held_slot_diagnosis_v1']
    WHERE version = 2;

ALTER TABLE worker_diagnostic_jobs
    ADD COLUMN receiver_id text,
    DROP CONSTRAINT worker_diagnostic_jobs_kind_check,
    ADD CHECK (kind IN ('sandbox_startup_v1','receiver_update_v1','service_restart_v1'));

UPDATE worker_diagnostic_jobs SET receiver_id='legacy' WHERE status<>'queued';

-- An update dispatched before this migration has no verified claimant. Do
-- not redispatch a possibly running installer or accept an unscoped result.
UPDATE worker_diagnostic_jobs SET status='completed', receiver_id=NULL,
    result='{"ok":false,"phase":"dispatch","error":"receiver_unverified"}',
    updated_at_ms=(extract(epoch FROM now()) * 1000)::bigint
    WHERE kind='receiver_update_v1' AND status='running';

ALTER TABLE held_slot_diagnostics ADD COLUMN receiver_id text;
UPDATE held_slot_diagnostics SET receiver_id='legacy' WHERE dispatched_at_ms IS NOT NULL;

UPDATE meta SET value='243' WHERE key='state_format_version';
