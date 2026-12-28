-- worker.capabilities.refresh queues a capabilities_refresh_v1 job for a node
-- whose receiver advertises it: the receiver leaves the refresh's operation id
-- in each polling slot, which reprobes and reports a fresh inventory at once.
SET LOCAL lock_timeout = '5s';
ALTER TABLE worker_diagnostic_jobs DROP CONSTRAINT worker_diagnostic_jobs_kind_check,
    ADD CONSTRAINT worker_diagnostic_jobs_kind_check CHECK (kind IN (
        'sandbox_startup_v1','receiver_update_v1','service_restart_v1','slot_release_v1',
        'slot_recover_archive_v1','capabilities_refresh_v1'));
SET LOCAL lock_timeout TO DEFAULT;
UPDATE meta SET value='390' WHERE key='state_format_version';
