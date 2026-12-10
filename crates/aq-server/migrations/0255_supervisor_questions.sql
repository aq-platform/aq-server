-- Supervisor questions (owner decision 2026-12-09): the global supervisor or a
-- project supervisor asks the owner an F5 question with 2..10 choices and a
-- recommended choice. It has no attempt, node, session or wait; its task is
-- optional. `asked_by` names the asking supervisor, whose inbox receives the
-- answer. The owner may answer such a question with free text instead of a
-- listed choice. Agent questions keep every attempt column set.
SET LOCAL lock_timeout = '5s';
ALTER TABLE question_decisions
 ALTER COLUMN attempt_id DROP NOT NULL,
 ALTER COLUMN node_id DROP NOT NULL,
 ALTER COLUMN task_id DROP NOT NULL,
 ALTER COLUMN session DROP NOT NULL,
 ALTER COLUMN attempt_generation DROP NOT NULL,
 ALTER COLUMN wait_id DROP NOT NULL,
 ADD COLUMN asked_by TEXT CHECK(asked_by IN ('global_supervisor','project_supervisor')),
 ADD COLUMN recommended_option_id TEXT CHECK(recommended_option_id ~ '^[a-z0-9][a-z0-9_-]{0,63}$'),
 ADD COLUMN recommendation_reason TEXT CHECK(char_length(recommendation_reason) BETWEEN 1 AND 300),
 DROP CONSTRAINT question_decisions_choice_answered,
 ADD CONSTRAINT question_decisions_choice_answered CHECK(options IS NULL OR state<>'answered' OR selected_option_id IS NOT NULL OR asked_by IS NOT NULL),
 ADD CONSTRAINT question_decisions_asker CHECK(CASE WHEN asked_by IS NULL THEN
     attempt_id IS NOT NULL AND node_id IS NOT NULL AND task_id IS NOT NULL AND session IS NOT NULL
     AND attempt_generation IS NOT NULL AND wait_id IS NOT NULL
     AND recommended_option_id IS NULL AND recommendation_reason IS NULL
   ELSE
     attempt_id IS NULL AND node_id IS NULL AND session IS NULL AND attempt_generation IS NULL
     AND wait_id IS NULL AND options IS NOT NULL AND recommended_option_id IS NOT NULL
   END);
ALTER TABLE owner_decision_escalations ALTER COLUMN task_id DROP NOT NULL;
SET LOCAL lock_timeout TO DEFAULT;
UPDATE meta SET value='255' WHERE key='state_format_version';
