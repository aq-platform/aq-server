//! `branch.renumber_migrations` (catalog 2.10.0, task e8fd200b): merge the
//! default branch into the task's forge branch, renumber the migrations the
//! result adds after main's newest with main's own tool, and push that under
//! the branch's lease ([`crate::migration_renumber`]). Like a branch refresh,
//! it moves the forge branch past the central result head; the host records
//! it as the result's refresh, so the check wait and the merge accept the new
//! head and the merge deletes both refs under their own leases.
use super::*;
use crate::migration_renumber::{RenumberError, RenumberJob, Renumbered, renumber};
use crate::result_guard;
use std::path::Path;
use std::time::Duration;

/// The longest one renumbering may take, clone, scripts and push included.
/// shortcut: a fixed budget; move it to Settings `delivery-limits` if a
/// repository ever needs longer.
pub const RENUMBER_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// One renumbering of a task's forge branch.
pub struct RenumberScope<'a> {
    pub branch: TaskOperation<'a>,
    pub version_tool_enabled: bool,
    /// The heads the forge branch may be at: the result head, the head the
    /// last publication left (its lease) and the head a recorded refresh made.
    pub accepted: Vec<&'a str>,
    pub now_ms: i64,
    /// Settings `delivery-limits.check_log_bytes`, frozen with the request:
    /// the most bytes of a failed step's output kept with the operation.
    pub output_bytes: u64,
}

impl Delivery {
    /// `branch.renumber_migrations`: `published {head}` once the forge
    /// branch is at the renumbered head, `passed` when the result's
    /// migrations already follow main's newest (nothing pushed), `conflict`
    /// when main does not merge in, `not_mergeable` when main has no tool or
    /// it fails (the diagnostic says which), and a refusal otherwise. The
    /// refresh it made is in [`Run::refreshed`].
    pub async fn branch_renumber_migrations(&self, scope: RenumberScope<'_>) -> Run {
        let RenumberScope {
            branch,
            version_tool_enabled,
            accepted,
            now_ms,
            output_bytes,
        } = scope;
        let remote = match self.github.git_remote(&branch.target.github).await {
            Ok(remote) => remote,
            Err(_) => return Run::done(Step::Done(Completion::refused("unreachable"))),
        };
        let reference = task_branch(branch.task);
        let scratch = self.scratch.clone().unwrap_or_else(std::env::temp_dir);
        let job = RenumberJob {
            version_tool_enabled,
            remote: &remote,
            branch: &reference,
            default_branch: &branch.target.default_branch,
            accepted: &accepted,
            operation: branch.operation,
            at_s: now_ms.div_euclid(1000),
            scratch: Path::new(&scratch),
            timeout: RENUMBER_TIMEOUT,
            output_bytes: usize::try_from(output_bytes).unwrap_or(usize::MAX),
        };
        let owner_draft = async {
            result_guard::owner_draft(self, branch.target, branch.task)
                .await
                .map_err(|_| RenumberError("could not verify draft state before push".into()))
        };
        let done = match renumber(&job, owner_draft).await {
            Ok(done) => done,
            Err(error) => {
                tracing::warn!(operation = %branch.operation, %error, "renumbering did not finish");
                return Run::done(Step::Done(Completion {
                    diagnostic: Some("renumber_unfinished"),
                    detail: Some(error.0),
                    ..Completion::refused("unreachable")
                }));
            }
        };
        // The outcomes are ones `aq.delivery.completed` already carries.
        let (completion, refreshed) = match done {
            Renumbered::OwnerDraft => (result_guard::completion(result_guard::OWNER_DRAFT), None),
            Renumbered::Pushed { from, main, head } => (
                Completion::new("published", json!({ "head": head })),
                Some(Refreshed::Renumbered {
                    from,
                    base: main,
                    head,
                }),
            ),
            Renumbered::Current { .. } => (Completion::new("passed", json!({})), None),
            Renumbered::Conflict { .. } => (Completion::new("conflict", json!({})), None),
            Renumbered::Failed { reason, output } => (
                Completion {
                    diagnostic: Some(reason),
                    detail: Some(output),
                    ..Completion::new("not_mergeable", json!({}))
                },
                None,
            ),
            Renumbered::Moved => (Completion::refused("head_changed"), None),
            Renumbered::NoBranch => (Completion::refused("not_published"), None),
        };
        Run {
            step: Some(Step::Done(completion)),
            observed: None,
            refreshed,
        }
    }
}
