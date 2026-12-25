-- Plan task R34: at the Setting `health_disk_free_bytes` the server orders a
-- disk reclaim from the host (aq-host-control, the spool's `.reclaim` request
-- type). One row per order: the free bytes that caused it, the policy sent
-- (from the Settings) and the host's answer, which lists what it freed and
-- what it left. `receipt` is NULL while the host has not answered; a host that
-- does not answer by `expires_at_ms` is recorded as `{"error":"host_timeout"}`.
SET LOCAL lock_timeout = '5s';
CREATE TABLE disk_reclaims (
    operation_id uuid PRIMARY KEY,
    requested_at_ms bigint NOT NULL CHECK (requested_at_ms > 0),
    expires_at_ms bigint NOT NULL CHECK (expires_at_ms >= requested_at_ms),
    free_bytes bigint NOT NULL CHECK (free_bytes >= 0),
    request jsonb NOT NULL,
    receipt jsonb,
    finished_at_ms bigint,
    CHECK ((receipt IS NULL) = (finished_at_ms IS NULL))
);
-- At most one order is open, whichever server process writes it.
CREATE UNIQUE INDEX disk_reclaims_one_open ON disk_reclaims((TRUE)) WHERE receipt IS NULL;
CREATE INDEX disk_reclaims_newest ON disk_reclaims(requested_at_ms DESC);
UPDATE meta SET value='360' WHERE key='state_format_version';
