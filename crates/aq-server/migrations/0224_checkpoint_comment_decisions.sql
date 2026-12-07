-- Checkpoint questions and the owner's Results comments (task 562a70cc).
--
-- A checkpoint is an agent question bound, when it is asked, to the exact
-- result revision the owner is asked to review. `signoff` says whether a
-- supervisor may record the owner's approval from an unambiguous Results
-- comment ('comment') or the owner must answer the question ('explicit').
CREATE TABLE question_checkpoints (
 decision_id uuid PRIMARY KEY REFERENCES question_decisions(decision_id) ON DELETE CASCADE,
 report_id uuid NOT NULL,
 report_revision text NOT NULL,
 signoff text NOT NULL CHECK(signoff IN ('comment','explicit')),
 FOREIGN KEY(report_id,report_revision) REFERENCES result_revision_pins(report_id,report_revision)
);
CREATE INDEX question_checkpoints_revision ON question_checkpoints(report_id,report_revision);

-- How the server authenticated each Results comment revision. The author_id
-- of a comment is the owner's id for the owner in a browser, for owner-mode
-- clients and for supervisors acting through the owner bridge alike, so only
-- this row tells them apart. A revision without a row is not human-attested.
CREATE TABLE result_comment_origins (
 comment_id uuid NOT NULL,
 revision bigint NOT NULL,
 origin text NOT NULL CHECK(origin IN ('human_session','supervisor','unattested')),
 supervisor_actor_id uuid,
 PRIMARY KEY(comment_id,revision),
 FOREIGN KEY(comment_id,revision) REFERENCES result_comment_revisions(comment_id,revision),
 CHECK((origin='supervisor')=(supervisor_actor_id IS NOT NULL))
);

-- One human comment revision on a pending checkpoint's result revision, queued
-- in the comment's transaction and delivered once to the project supervisor.
-- Queued rows are delivered again after a restart; 'skipped' means the
-- checkpoint was no longer pending when its turn came.
CREATE TABLE checkpoint_feedback_deliveries (
 decision_id uuid NOT NULL REFERENCES question_decisions(decision_id) ON DELETE CASCADE,
 comment_id uuid NOT NULL,
 comment_revision bigint NOT NULL,
 project_id uuid NOT NULL,
 state text NOT NULL DEFAULT 'queued' CHECK(state IN ('queued','delivered','skipped')),
 queued_at_ms bigint NOT NULL CHECK(queued_at_ms>=0),
 message_id uuid,
 settled_at_ms bigint CHECK(settled_at_ms>=0),
 PRIMARY KEY(decision_id,comment_id,comment_revision),
 FOREIGN KEY(comment_id,comment_revision) REFERENCES result_comment_revisions(comment_id,revision),
 CHECK((state='delivered')=(message_id IS NOT NULL)),
 CHECK((state='queued')=(settled_at_ms IS NULL))
);
CREATE INDEX checkpoint_feedback_queued ON checkpoint_feedback_deliveries(queued_at_ms) WHERE state='queued';

-- What was recorded from one immutable comment revision: who said what (the
-- comment, its revision and author), on which result revision, who acted (the
-- supervisor, or the owner directly) and the outcome. At most one approval per
-- checkpoint; the row is immutable.
CREATE TABLE checkpoint_comment_outcomes (
 operation_id uuid PRIMARY KEY,
 decision_id uuid NOT NULL REFERENCES question_decisions(decision_id) ON DELETE CASCADE,
 decision_revision bigint NOT NULL CHECK(decision_revision>0),
 comment_id uuid NOT NULL,
 comment_revision bigint NOT NULL,
 author_id uuid NOT NULL REFERENCES users(id),
 report_id uuid NOT NULL,
 report_revision text NOT NULL,
 acting_user_id uuid NOT NULL REFERENCES users(id),
 supervisor_actor_id uuid,
 outcome text NOT NULL CHECK(outcome IN ('approved','clarification_requested','changes_requested')),
 message text CHECK(octet_length(message) BETWEEN 1 AND 4096),
 reply_comment_id uuid,
 recorded_at_ms bigint NOT NULL CHECK(recorded_at_ms>=0),
 FOREIGN KEY(comment_id,comment_revision) REFERENCES result_comment_revisions(comment_id,revision),
 CHECK((outcome='clarification_requested')=(message IS NOT NULL AND reply_comment_id IS NOT NULL))
);
CREATE UNIQUE INDEX checkpoint_comment_one_answer ON checkpoint_comment_outcomes(decision_id) WHERE outcome<>'clarification_requested';
CREATE INDEX checkpoint_comment_outcomes_decision ON checkpoint_comment_outcomes(decision_id);
CREATE TRIGGER immutable_row BEFORE UPDATE ON checkpoint_comment_outcomes
 FOR EACH ROW EXECUTE FUNCTION result_feedback_immutable();
CREATE TRIGGER immutable_row BEFORE UPDATE OR DELETE ON result_comment_origins
 FOR EACH ROW EXECUTE FUNCTION result_feedback_immutable();
UPDATE meta SET value='224' WHERE key='state_format_version';
