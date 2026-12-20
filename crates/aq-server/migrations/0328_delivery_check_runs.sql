-- Catalog 2.14.0 (agent-run checks, P34). A task's own agent can publish its
-- branch, open a draft pull request and wait for its checks through a playbook
-- run it started. `check_runs` counts those waits for `work.read`'s fact of the
-- same name, which a playbook compares with the project's max_check_runs.
-- `checks_draft` marks a draft pull request such a run opened: delivery marks
-- it ready for review before it publishes a result, so it is never taken for
-- an owner's draft hold.
SET LOCAL lock_timeout = '5s';
ALTER TABLE delivery_pull_requests
    ADD COLUMN check_runs INTEGER NOT NULL DEFAULT 0 CHECK (check_runs >= 0),
    ADD COLUMN checks_draft BOOLEAN NOT NULL DEFAULT FALSE;
UPDATE meta SET value='328' WHERE key='state_format_version';
