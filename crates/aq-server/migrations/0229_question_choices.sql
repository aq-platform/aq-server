-- Creator-defined question choices and exact Results links. A choice question
-- stores its 2..10 ordered options; its answer records the chosen option ID and
-- that option's label as the answer text. A question may link one exact result
-- revision. Legacy free-text questions keep every new column NULL.
SET LOCAL lock_timeout = '5s';
ALTER TABLE owner_decision_escalations
 DROP CONSTRAINT owner_decision_escalations_choices_check,
 ADD CONSTRAINT owner_decision_escalations_choices_check
 CHECK (jsonb_typeof(choices)='array' AND jsonb_array_length(choices) BETWEEN 2 AND 10);
ALTER TABLE owner_gate_replies
 DROP CONSTRAINT owner_gate_replies_choice_check,
 ADD CONSTRAINT owner_gate_replies_choice_check
 CHECK (choice IN ('allow', 'keep_blocked') OR choice ~ '^c([1-9]|10)$');
ALTER TABLE question_decisions
 ADD COLUMN options JSONB CHECK(options IS NULL OR (jsonb_typeof(options)='array' AND jsonb_array_length(options) BETWEEN 2 AND 10 AND octet_length(options::text)<=8192)),
 ADD COLUMN selected_option_id TEXT CHECK(selected_option_id IS NULL OR selected_option_id ~ '^[a-z0-9][a-z0-9_-]{0,63}$'),
 ADD COLUMN result_id UUID,
 ADD COLUMN result_revision TEXT CHECK(result_revision IS NULL OR result_revision ~ '^[0-9a-f]{64}$'),
 ADD CONSTRAINT question_decisions_result_link CHECK((result_id IS NULL)=(result_revision IS NULL)),
 ADD CONSTRAINT question_decisions_choice CHECK(selected_option_id IS NULL OR (options IS NOT NULL AND state='answered')),
 ADD CONSTRAINT question_decisions_choice_answered CHECK(options IS NULL OR state<>'answered' OR selected_option_id IS NOT NULL);
CREATE INDEX question_decisions_result ON question_decisions(result_id,result_revision) WHERE result_id IS NOT NULL;
SET LOCAL lock_timeout TO DEFAULT;
UPDATE meta SET value='229' WHERE key='state_format_version';
