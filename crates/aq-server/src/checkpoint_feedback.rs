//! Owner approval of checkpoint questions from Results comments (task
//! 562a70cc).
//!
//! A checkpoint is an agent question bound, when it is asked, to the result
//! revision the owner is asked to review (`question_checkpoints`). A Results
//! comment revision records how the server authenticated it
//! (`result_comment_origins`): the owner's browser session, a supervisor
//! acting through the owner bridge, or neither. The comment's `author_id` is
//! the owner's in all three cases, so only the origin row tells a human from
//! owner-mode automation.
//!
//! A human comment revision on a pending checkpoint's exact result revision
//! is queued in its own transaction (`checkpoint_feedback_deliveries`) and
//! delivered once to the project supervisor; queued rows are delivered again
//! after a restart. The supervisor answers with `question.comment_decide`,
//! naming the immutable comment revision. The server checks the human origin,
//! the project, the bound result revision, the pending decision revision and
//! that the comment is current and newer than the question, then approves
//! (answering the question, so the waiting attempt continues), records
//! requested changes, or posts one clarifying question in the comment's
//! thread. Every outcome is retained with the comment, its author, the result
//! revision and the acting supervisor (`checkpoint_comment_outcomes`). A
//! checkpoint asked with `signoff: explicit` is never approved from a comment,
//! and ordinary questions are untouched.
pub(crate) mod action;
mod decide;
mod deliver;
mod origin;
pub(crate) mod recovery;
pub use decide::{Actor, DecideError, Decision, Outcome, decide};
pub(crate) use deliver::settle_answered;
pub use deliver::{deliver_pending, run};
pub use origin::{CommentOrigin, Origin};
pub(crate) use origin::{record_comment, with_origin};
