-- Self-repair R10. A supervisor's delivery hold may name the merge, deploy or
-- task it waits for (`ends_on`: {"on":"merge"|"deploy"|"task", "project_id",
-- and one of "task_id", "pull_request", "commit"}). AQ withdraws the hold when
-- that has happened. A pause carries the same object as `ends_on.until` in
-- `task_holds`, beside the `task.resume` command that still ends it.
ALTER TABLE delivery_admission_holds ADD COLUMN ends_on JSONB
  CHECK (ends_on IS NULL OR ends_on->>'on' IN ('merge','deploy','task'));
-- A pending question whose task is closed is closed too: nobody is left to
-- act on the answer. `closed` is the third state, beside pending and answered.
ALTER TABLE question_decisions
  DROP CONSTRAINT question_decisions_state_check,
  DROP CONSTRAINT question_decisions_check1,
  ADD COLUMN closed_at_ms BIGINT,
  ADD CONSTRAINT question_decisions_state_check CHECK (state IN ('pending','answered','closed')),
  ADD CONSTRAINT question_decisions_unanswered CHECK ((state<>'answered')=(answer IS NULL AND answered_by IS NULL AND answer_operation_id IS NULL AND receipt_digest IS NULL AND answered_at_ms IS NULL AND delivery IS NULL)),
  ADD CONSTRAINT question_decisions_closed CHECK ((state='closed')=(closed_at_ms IS NOT NULL));
UPDATE meta SET value='371' WHERE key='state_format_version';
