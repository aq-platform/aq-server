-- Qualification that is safe to switch on (self-repair R16). A node is now
-- qualified by the project's `node_check` Setting, which tests the node and
-- not the project's main; `sandbox_check` is only what agents run before
-- handing back.
--
-- A result is kept per sandbox setup (`setup_digest`, sha256 of the job's
-- setup), so a pass in one environment no longer counts for another.
-- `standing` says an earlier pass of this row still qualifies the node while
-- its new job (new boot, worker build or commands) is open.
SET LOCAL lock_timeout = '5s';

-- Results under the old key say nothing about a setup; nodes prove them again.
DELETE FROM node_project_qualifications;
ALTER TABLE node_project_qualifications
    ADD COLUMN setup_digest TEXT NOT NULL CHECK (setup_digest ~ '^[0-9a-f]{64}$'),
    ADD COLUMN standing BOOLEAN NOT NULL DEFAULT false,
    DROP CONSTRAINT node_project_qualifications_pkey,
    ADD PRIMARY KEY (node_id, project_id, harness, setup_digest);

UPDATE meta SET value='364' WHERE key='state_format_version';
