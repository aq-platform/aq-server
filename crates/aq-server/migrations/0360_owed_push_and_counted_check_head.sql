-- Self-repair R30: an owed push is recorded on the attempt's git grant, so
-- the grant accepts the push even while another hold is the task's current
-- one (the `source_push_owed` hold is recorded only when no hold is current).
-- R20: a check run is counted once per head; `check_runs_head` is the pull
-- request head the last counted run waited on.
SET LOCAL lock_timeout = '5s';
ALTER TABLE delivery_git_grants ADD COLUMN push_owed boolean NOT NULL DEFAULT false;
UPDATE delivery_git_grants g SET push_owed=true FROM task_holds h
  WHERE h.attempt_id=g.attempt_id AND h.reason='source_push_owed' AND h.cleared_at IS NULL;
ALTER TABLE delivery_pull_requests ADD COLUMN check_runs_head text;
SET LOCAL lock_timeout TO DEFAULT;
UPDATE meta SET value='360' WHERE key='state_format_version';
