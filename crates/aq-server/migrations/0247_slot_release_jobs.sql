-- The owner or the global supervisor orders a worker to free one slot it reports held.
SET LOCAL lock_timeout = '5s';
ALTER TABLE worker_diagnostic_jobs DROP CONSTRAINT worker_diagnostic_jobs_kind_check,
    ADD COLUMN slot integer CHECK (slot BETWEEN 1 AND 1024),
    ADD CONSTRAINT worker_diagnostic_jobs_kind_check
        CHECK (kind IN ('sandbox_startup_v1','receiver_update_v1','slot_release_v1')),
    ADD CONSTRAINT worker_diagnostic_jobs_slot_kind CHECK ((kind='slot_release_v1') = (slot IS NOT NULL));
-- The job kinds a node's receiver names: a job goes only to a receiver that runs it, and the
-- worker deployer updates only a machine whose receiver names receiver_update_v1.
ALTER TABLE worker_diagnostic_receivers ADD COLUMN features jsonb, ADD COLUMN features_at_ms bigint;
UPDATE meta SET value='247' WHERE key='state_format_version';
