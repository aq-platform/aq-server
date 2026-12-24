-- A returned task whose branch merges main cleanly is leased at the merge
-- commit AQ made in central Git. No source transfer or checkpoint import
-- records that commit, so nothing held it and the task could never be
-- offered again. One row is the retention handle AQ took for such a lease;
-- it is released after the task's LFS custody finished. Additive: an older
-- server keeps running.
SET LOCAL lock_timeout = '5s';
CREATE TABLE task_lease_handles (
    handle UUID PRIMARY KEY,
    task_id UUID NOT NULL,
    repository_id UUID NOT NULL,
    binding_generation BIGINT NOT NULL CHECK (binding_generation > 0),
    commit_oid TEXT NOT NULL CHECK (commit_oid ~ '^[0-9a-f]{40}$'),
    -- The last offer that leased the commit.
    used_at_ms BIGINT NOT NULL,
    released_at_ms BIGINT
);
CREATE UNIQUE INDEX task_lease_handles_live
    ON task_lease_handles (task_id, repository_id, binding_generation, commit_oid)
    WHERE released_at_ms IS NULL;
SET LOCAL lock_timeout TO DEFAULT;

UPDATE meta SET value='353' WHERE key='state_format_version';
