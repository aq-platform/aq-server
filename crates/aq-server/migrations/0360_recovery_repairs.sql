CREATE TABLE recovery_repairs (
    signature text PRIMARY KEY,
    task_id uuid UNIQUE NOT NULL,
    project_id uuid NOT NULL,
    workspace_id uuid NOT NULL,
    graph_body jsonb NOT NULL,
    created_at_ms bigint NOT NULL,
    confirmed boolean NOT NULL DEFAULT false
);

CREATE TABLE recovery_failure_evidence (
    episode text PRIMARY KEY,
    signature text NOT NULL,
    node_id uuid,
    slot integer,
    attempt_id uuid,
    task_id uuid,
    archive_id uuid,
    code text NOT NULL,
    cause text NOT NULL,
    first_seen_ms bigint NOT NULL,
    last_seen_ms bigint NOT NULL,
    repair_task_id uuid REFERENCES recovery_repairs(task_id)
);
CREATE INDEX recovery_failure_signature ON recovery_failure_evidence (signature, last_seen_ms);

ALTER TABLE worker_diagnostic_jobs DROP CONSTRAINT worker_diagnostic_jobs_kind_check,
    DROP CONSTRAINT worker_diagnostic_jobs_slot_kind,
    ADD COLUMN archive_id uuid,
    ADD CONSTRAINT worker_diagnostic_jobs_kind_check CHECK (kind IN (
        'sandbox_startup_v1','receiver_update_v1','service_restart_v1','slot_release_v1','slot_recover_archive_v1')),
    ADD CONSTRAINT worker_diagnostic_jobs_slot_kind CHECK (
        (kind IN ('slot_release_v1','slot_recover_archive_v1')) = (slot IS NOT NULL)),
    ADD CONSTRAINT worker_diagnostic_jobs_archive_kind CHECK (
        (kind='slot_recover_archive_v1') = (archive_id IS NOT NULL));

<<<<<<<< HEAD:crates/aq-server/migrations/0348_recovery_repairs.sql
UPDATE meta SET value='348' WHERE key='state_format_version';
========
UPDATE meta SET value='360' WHERE key='state_format_version';
>>>>>>>> refs/remotes/central/main:crates/aq-server/migrations/0360_recovery_repairs.sql
