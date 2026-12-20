-- Automatic qualification (self-repair P46). A node takes a project's work
-- for a harness only after the project's `sandbox_check` Setting passed in
-- that node's sandbox, set up as the attempt's would be, at the node's
-- current boot and worker build. It replaces the operator's hand-edited map
-- `[projects.hosted_git_postgres_nodes]`.
--
-- The row is also the job: `passed` NULL means the node has a qualification
-- job to run (`POST /v1/worker/environments/qualify/claim`). A new boot, a
-- new worker build or changed commands queue a new job in place of the row.
SET LOCAL lock_timeout = '5s';

CREATE TABLE node_project_qualifications (
    node_id UUID NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
    project_id UUID NOT NULL,
    harness TEXT NOT NULL CHECK (octet_length(harness) BETWEEN 1 AND 128),
    boot_id UUID NOT NULL,
    worker_build TEXT NOT NULL CHECK (octet_length(worker_build) BETWEEN 1 AND 128),
    -- sha256 of the commands as a JSON array.
    check_digest TEXT NOT NULL CHECK (check_digest ~ '^[0-9a-f]{64}$'),
    job_id UUID NOT NULL UNIQUE,
    -- What the node runs: the commands and the attempt's sandbox setup.
    job JSONB NOT NULL CHECK (jsonb_typeof(job) = 'object'),
    -- The project's repository and main head the job checks out, when known.
    repository_id UUID,
    commit TEXT CHECK (commit ~ '^[0-9a-f]{40}$'),
    passed BOOLEAN,
    output_tail TEXT NOT NULL DEFAULT '' CHECK (octet_length(output_tail) <= 4096),
    checked_at_ms BIGINT,
    -- The project's supervisor was told that this failure left the project
    -- with no qualified node.
    notified BOOLEAN NOT NULL DEFAULT false,
    PRIMARY KEY (node_id, project_id, harness)
);
CREATE INDEX node_project_qualifications_pending
    ON node_project_qualifications(node_id) WHERE passed IS NULL;

UPDATE meta SET value='345' WHERE key='state_format_version';
