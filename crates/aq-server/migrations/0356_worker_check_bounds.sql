-- Owner worker checks (worker_diagnostic_jobs) are bounded: a check that makes
-- no progress past its deadline, or whose boot is gone, expires; the owner or
-- the global supervisor can cancel one that is not progressing. Either way the
-- check leaves the active set, so it no longer blocks the node's next check,
-- and an immutable closure receipt keeps who or what closed it and why.
SET LOCAL lock_timeout = '5s';
ALTER TABLE worker_diagnostic_jobs
    DROP CONSTRAINT worker_diagnostic_jobs_status_check,
    ADD CONSTRAINT worker_diagnostic_jobs_status_check
        CHECK (status IN ('queued','running','completed','expired','cancelled')),
    -- The node's boot when the check was requested; NULL when none was known.
    ADD COLUMN boot_id uuid,
    -- Who asked: the owner or the global supervisor (NULL before this migration).
    ADD COLUMN caller_kind text CHECK (caller_kind IN ('owner','global_supervisor')),
    ADD COLUMN supervisor_id uuid;

CREATE TABLE worker_check_closures (
    operation_id uuid PRIMARY KEY REFERENCES worker_diagnostic_jobs(id),
    node_id uuid NOT NULL,
    kind text NOT NULL,
    slot integer,
    outcome text NOT NULL CHECK (outcome IN ('expired','cancelled')),
    reason_code text NOT NULL CHECK (reason_code IN ('no_progress','boot_gone','node_revoked','cancelled')),
    reason text CHECK (length(reason) BETWEEN 1 AND 2048),
    caller_kind text NOT NULL CHECK (caller_kind IN ('server','owner','global_supervisor')),
    actor_id uuid,
    supervisor_id uuid,
    previous_status text NOT NULL CHECK (previous_status IN ('queued','running')),
    receiver_id text,
    boot_id uuid,
    requested_at_ms bigint NOT NULL,
    last_progress_at_ms bigint NOT NULL,
    closed_at_ms bigint NOT NULL,
    CHECK ((outcome = 'cancelled') = (reason_code = 'cancelled')),
    CHECK ((outcome = 'cancelled') = (reason IS NOT NULL)),
    CHECK ((caller_kind = 'server') = (outcome = 'expired'))
);
CREATE INDEX worker_check_closures_recent ON worker_check_closures(closed_at_ms DESC);
CREATE FUNCTION worker_check_closure_immutable() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
 RAISE EXCEPTION 'immutable worker check closure' USING ERRCODE='23514';
END $$;
CREATE TRIGGER worker_check_closure_immutable BEFORE UPDATE OR DELETE ON worker_check_closures
 FOR EACH ROW EXECUTE FUNCTION worker_check_closure_immutable();
UPDATE meta SET value='356' WHERE key='state_format_version';
