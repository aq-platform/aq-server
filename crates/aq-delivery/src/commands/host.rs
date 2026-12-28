//! The host's side of the delivery commands in PostgreSQL: the request the
//! host freezes when it accepts a command, one step of a running operation,
//! the facts the steps leave behind (`delivery_pull_requests`,
//! `delivery_main_heads`) and where a project's work is delivered. The server
//! keeps only its own operation bookkeeping (the effect row, the operation row
//! and the completion event). Nothing here decides anything about a result.
use super::requeue::{QueueRecovery, Recovery};
use super::{
    Completion, Delivery, DeliveryTarget, FrozenCommand, GitTarget, MergeGuard, MergeObservation,
    PullRequestObserved, Refreshed, Run, SocketGit, Step, TaskOperation, bounded_text,
    bounded_wait_ms, merge_method, without_delivery, without_target,
};
use crate::DeliveryError;
use crate::github::{GitHubApp, GitHubAppConfig};
use crate::policy::{GitHubAdapter, GitHubRepository, UnconfiguredGitHub};
use crate::result_guard;
use crate::retained_publication::{self, PublicationRead};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};
use std::{path::Path, sync::Arc, time::Duration};
use uuid::Uuid;

/// The longest title and body the host sends with a pull request.
const TITLE_BYTES: usize = 256;
const BODY_BYTES: usize = 16 * 1024;

impl Delivery {
    /// The commands over the aq-git socket and the configured GitHub App.
    /// Without an App every forge call refuses, and says why.
    pub fn configured(git_socket: &Path, app: Option<&GitHubAppConfig>) -> Self {
        let github: Arc<dyn GitHubAdapter> = match GitHubApp::from_config(app) {
            Ok(app) => Arc::new(app),
            Err(_) => Arc::new(UnconfiguredGitHub),
        };
        Self::new(Arc::new(SocketGit::new(git_socket)), github)
    }

    /// The same commands, giving each aq-git call `deadline` (Settings
    /// `delivery-limits.git_transfer_timeout_ms`).
    pub fn git_waiting(&self, git_socket: &Path, deadline: Duration) -> Self {
        Self {
            git: Arc::new(SocketGit::new(git_socket).waiting(deadline)),
            ..self.clone()
        }
    }
}

/// Where a bound project's work is delivered: the forge repository and the
/// default branch onboarding recorded for the binding's repository. `None`
/// when onboarding recorded neither.
pub async fn onboarded_target(
    db: impl sqlx::PgExecutor<'_>,
    project: Uuid,
    git: GitTarget,
) -> Result<Option<DeliveryTarget>, sqlx::Error> {
    let Some(state) = crate::repository_onboarding::delivery_state(
        db,
        project,
        git.repository_id,
        git.binding_generation,
    )
    .await?
    else {
        return Ok(None);
    };
    let github = &state["request"]["github"];
    let (Some(owner), Some(name), Some(branch)) = (
        github["owner"]
            .as_str()
            .filter(|s| crate::repository_onboarding::slug(s)),
        github["name"]
            .as_str()
            .filter(|s| crate::repository_onboarding::slug(s)),
        state["default_branch"].as_str(),
    ) else {
        return Ok(None);
    };
    Ok(Some(DeliveryTarget {
        git,
        github: GitHubRepository {
            owner: owner.into(),
            name: name.into(),
        },
        default_branch: branch.into(),
    }))
}

/// The body of a draft a task agent's check run (P34) opens. It describes no
/// result: the run has none, and a result an earlier attempt retained never
/// describes the head a running attempt pushed (task 312c8c59).
pub const CHECK_RUN_BODY: &str = "Draft opened by a check run of this task's agent. \
It runs the project's required checks on the task branch as the agent left it; \
it is not a delivered result.";

/// The title and the body of a task's pull request: the task's own title
/// (`AQ task <id>` without one) and, bounded, the conclusion of exactly
/// `result`, the result whose head the pull request publishes. A report of
/// another attempt or an older report of this one is never used (task
/// 312c8c59); `None` (a check run's draft) is [`CHECK_RUN_BODY`].
pub async fn pull_request_text(
    pool: &PgPool,
    task: Uuid,
    result: Option<Uuid>,
    title: Option<&str>,
) -> Result<(String, String), sqlx::Error> {
    let conclusion: Option<String> = match result {
        Some(result) => sqlx::query_scalar(
            "SELECT convert_from(r.report_bytes,'UTF8')::jsonb->>'conclusion' \
             FROM execution_attempts a JOIN profiled_result_reports r ON r.attempt_id=a.attempt_id \
             WHERE a.task_id=$1 AND r.report_id=$2",
        )
        .bind(task)
        .bind(result)
        .fetch_optional(pool)
        .await?
        .flatten(),
        None => Some(CHECK_RUN_BODY.to_owned()),
    };
    let title = title
        .filter(|t| !t.trim().is_empty())
        .map_or_else(|| format!("AQ task {task}"), str::to_owned);
    Ok((
        bounded_text(&title, TITLE_BYTES).replace(['\n', '\r'], " "),
        bounded_text(conclusion.as_deref().unwrap_or(""), BODY_BYTES).to_owned(),
    ))
}

/// Why a task agent's check run (P34) is refused before it publishes, opens
/// or waits on anything (tasks 312c8c59 and 76596966).
///
/// The rule: a check run publishes the task branch as the running attempt
/// pushed it, so it is refused only while a retained result of the task can
/// still be delivered. Delivery acts on a result only while its attempt holds
/// the task (`DeliveryPort::lock_current`), and `task.delivery.release`
/// refuses a retained result once a newer attempt started
/// (`delivery_result_superseded`). A result whose attempt no longer holds the
/// task, while another attempt (the one whose agent asks) holds it, and that
/// has no delivery operation still running, can no longer be published,
/// opened, checked or merged by delivery: the check run proceeds. Its
/// retained source (`aq.git-task-ref/<result>`) is never touched by a check
/// run, which publishes only the task branch, and a pull request it finished
/// is never reused (`retired_pull_requests`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckRunRefusal {
    /// The task has a retained result that is still its to deliver: its
    /// attempt holds the task, or no other attempt does. The task's branch,
    /// pull request and lease belong to that result's delivery; a running
    /// attempt's push must not be opened, checked or merged under it.
    RetainedResult { attempt: Uuid, result: Uuid },
    /// An earlier attempt's result, whose attempt no longer holds the task,
    /// still has a delivery operation running. That operation may still act
    /// on the task's branch or pull request until it completes (as stale).
    DeliveryRunning {
        attempt: Uuid,
        result: Uuid,
        operation: Uuid,
    },
}
impl CheckRunRefusal {
    /// The typed code supervisors read (`platform.diagnostics`), recorded
    /// with the refused effect and shown in run inspection.
    pub fn code(&self) -> &'static str {
        match self {
            Self::RetainedResult { .. } => "check_run_retained_result",
            Self::DeliveryRunning { .. } => "check_run_delivery_running",
        }
    }
    /// The catalog refusal the command answers: like any other command a
    /// check run is not served, `unknown_task`.
    pub fn reason(&self) -> &'static str {
        "unknown_task"
    }
    /// What was refused, naming the result (and operation) in the way.
    pub fn detail(&self) -> String {
        match self {
            Self::RetainedResult { attempt, result } => format!(
                "result {result} of attempt {attempt} is retained and is still this task's to \
                 deliver; a check run would publish over its branch and pull request"
            ),
            Self::DeliveryRunning {
                attempt,
                result,
                operation,
            } => format!(
                "delivery operation {operation} of result {result} (attempt {attempt}, which no \
                 longer holds the task) is still running"
            ),
        }
    }
    /// The next action, naming the command that clears the refusal.
    pub fn required_action(&self) -> String {
        match self {
            Self::RetainedResult { result, .. } => format!(
                "hand in without hosted checks, or ask a supervisor: task.delivery.show names \
                 result {result}; once a newer attempt holds the task, task.delivery.settle \
                 result_id {result} settles it as not deliverable, or its delivery finishes it; \
                 then start the checks playbook again"
            ),
            Self::DeliveryRunning { operation, .. } => format!(
                "wait for delivery operation {operation} to complete (operation.show), then \
                 start the checks playbook again"
            ),
        }
    }
}

/// The [`CheckRunRefusal`] for a check run of `task`, if any (see its rule).
/// A launch failure, which never ran, retains no result.
pub async fn check_run_refusal(
    db: &mut PgConnection,
    task: Uuid,
) -> Result<Option<CheckRunRefusal>, sqlx::Error> {
    let retained: Vec<(Uuid, Uuid, bool, bool, Option<Uuid>)> = sqlx::query_as(concat!(
        "SELECT h.attempt_id,h.report_id,a.holds_task,",
        "EXISTS(SELECT 1 FROM execution_attempts b WHERE b.task_id=a.task_id ",
        "AND b.attempt_id<>a.attempt_id AND b.holds_task),",
        "(SELECT o.operation_id FROM playbook_host_operations o WHERE o.subject_id=a.task_id::text ",
        "AND o.status='running' AND o.request#>>'{result_ready,result_id}'=h.report_id::text ",
        "ORDER BY o.created_at_ms,o.operation_id LIMIT 1) ",
        "FROM execution_attempts a ",
        "JOIN profiled_result_heads h ON h.attempt_id=a.attempt_id ",
        "JOIN profiled_result_reports r ON (r.attempt_id,r.report_id)=(h.attempt_id,h.report_id) ",
        "WHERE a.task_id=$1 AND NOT ",
        aq_machine_control::launch_failure_sql!("r"),
        " ORDER BY h.report_id",
    ))
    .bind(task)
    .fetch_all(&mut *db)
    .await?;
    let live = retained
        .iter()
        .find(|(_, _, holds, replaced, _)| *holds || !*replaced)
        .map(|&(attempt, result, ..)| CheckRunRefusal::RetainedResult { attempt, result });
    let running = || {
        retained
            .iter()
            .find_map(|&(attempt, result, _, _, running)| {
                running.map(|operation| CheckRunRefusal::DeliveryRunning {
                    attempt,
                    result,
                    operation,
                })
            })
    };
    Ok(live.or_else(running))
}

/// Whom an accepted command is about, as the host resolved it.
#[derive(Debug, Clone)]
pub struct Accepting<'a> {
    pub command: &'a str,
    pub project: Uuid,
    /// `None` for `main.sync`, and for a task the host does not know.
    pub task: Option<Uuid>,
    /// The commit the task's result was retained at, or `""`.
    pub head: &'a str,
    /// The operation's subject, as the host names it.
    pub subject: Value,
    /// `pull_request.open`: the title and the body ([`pull_request_text`]).
    pub text: Option<(String, String)>,
    /// `pull_request.await_checks`: Settings
    /// `delivery-limits.longest_check_wait_ms`.
    pub longest_check_wait_ms: Option<u64>,
    /// Settings `delivery-limits.pr_head_owner_id`.
    pub pr_head_owner_id: Option<u64>,
    /// `pull_request.await_checks` and `pull_request.merge`: Settings
    /// `delivery-limits.check_log_bytes`.
    pub check_log_bytes: Option<u64>,
    /// `pull_request.merge`: Settings
    /// `delivery-limits.longest_merge_queue_wait_ms`.
    pub longest_merge_queue_wait_ms: Option<u64>,
    /// Check and merge operations pin the resolved target at acceptance.
    pub target: Option<DeliveryTarget>,
    /// The latest attempt/result for merge evidence.
    pub result_ids: Option<(Uuid, Uuid)>,
    /// `branch.publish`: the task's recorded pull request, when an earlier
    /// result finished it ([`super::retirement`]).
    pub retired: Option<super::RetiredPullRequest>,
    /// The command comes from a playbook run the task's own agent started
    /// (P34): it acts on the task branch's current head, not on a result.
    pub checks_run: bool,
}

/// The request the host freezes when it accepts a command from the playbook's
/// `input`, which [`Delivery::step`] runs later; `Err(reason)` is the
/// catalog's refusal, answered at once instead.
pub async fn frozen_request(
    pool: &PgPool,
    accepting: Accepting<'_>,
    input: &Value,
    now_ms: i64,
) -> Result<Result<Value, &'static str>, DeliveryError> {
    let Accepting { command, task, .. } = accepting;
    let mut request = json!({
        "command": command,
        "project": accepting.project.to_string(),
        "task": task.map(|t| t.to_string()),
        "subject": accepting.subject,
    });
    let known: Option<(i64, String)> = match task {
        Some(task) => {
            sqlx::query_as("SELECT number,state FROM delivery_pull_requests WHERE task_id=$1")
                .bind(task)
                .fetch_optional(pool)
                .await?
        }
        None => None,
    };
    let number = |(n, _): &(i64, String)| u64::try_from(*n).unwrap_or(0);
    if accepting.checks_run {
        return checks_run_request(pool, accepting, request, known, input, now_ms).await;
    }
    match command {
        "branch.publish" => {
            let Some(task) = task.filter(|_| !accepting.head.is_empty()) else {
                return Ok(Err("no_branch"));
            };
            // The lease: the head the last publication put on the forge.
            let last = published_head(pool, task).await?;
            request["expected_old"] = json!(last);
            if let Some(target) = &accepting.target {
                request["publication_target"] = serde_json::to_value(target)?;
            }
            request["pull_request"] = json!(known.as_ref().map(number));
            request["result_head"] = json!(accepting.head);
            // An earlier result's finished pull request cannot carry this one.
            // Lease on the forge branch as it is now, and let `pull_request.open`
            // open a new pull request (task 5e6ef613).
            if let Some(retired) = accepting
                .retired
                .as_ref()
                .filter(|r| known.as_ref().map(number) == Some(r.number))
            {
                request["expected_old"] = json!(retired.lease);
                request["pull_request"] = Value::Null;
                request["retired_pull_request"] = json!(retired.number);
            }
        }
        "pull_request.open" => {
            let (title, body) = accepting
                .text
                .ok_or(DeliveryError::InvalidInput("pull request text"))?;
            request["title"] = json!(title);
            request["body"] = json!(body);
            request["pull_request"] = json!(known.as_ref().map(number));
            if let Some(task) = task {
                let retired = super::retired::retired_numbers(pool, task).await?;
                // Publication reads the forge. The cached PR may still say open
                // after an external merge.
                if known.as_ref().is_some_and(|k| retired.contains(&number(k))) {
                    request["pull_request"] = Value::Null;
                }
                if !retired.is_empty() {
                    request["retired_pull_requests"] = json!(retired);
                }
            }
        }
        "pull_request.merge" => {
            if let Err(reason) =
                accepting.freeze_merge(&mut request, input, known.as_ref(), now_ms)?
            {
                return Ok(Err(reason));
            }
            if let (Some(task), Some(target)) = (task, &accepting.target) {
                request["pull_request_head"] = json!(
                    eligible_merge_head(
                        pool,
                        (accepting.project, task, target),
                        accepting.head,
                        &request,
                    )
                    .await?
                );
            }
        }
        "pull_request.close" => {
            request["pull_request"] = json!(known.as_ref().map(number));
            request["result_head"] = json!(accepting.head);
            request["pull_request_head"] = json!(accepting.checked_head(pool, &request).await?);
        }
        "pull_request.await_checks" => {
            request["pull_request"] = json!(known.as_ref().map(number));
            accepting.freeze_wait(&mut request, input, now_ms)?;
        }
        "branch.renumber_migrations" => {
            let Some(task) = task.filter(|_| !accepting.head.is_empty()) else {
                return Ok(Err("no_branch"));
            };
            // The heads the forge branch may be at: the last publication's
            // lease and a refresh recorded for this result head.
            request["result_head"] = json!(accepting.head);
            request["expected_old"] = json!(published_head(pool, task).await?);
            request["pull_request"] = json!(known.as_ref().map(number));
            request["pull_request_head"] = json!(accepting.checked_head(pool, &request).await?);
            request["renumber_target"] = serde_json::to_value(&accepting.target)?;
            request["check_log_bytes"] = json!(accepting.check_log_bytes.unwrap_or(0));
        }
        _ => {}
    }
    Ok(Ok(request))
}

/// The request of a command from a task agent's check run (P34): publish
/// the task branch, open a draft pull request, or wait for its checks. The
/// pull request a finished result left is never reused.
async fn checks_run_request(
    pool: &PgPool,
    accepting: Accepting<'_>,
    mut request: Value,
    known: Option<(i64, String)>,
    input: &Value,
    now_ms: i64,
) -> Result<Result<Value, &'static str>, DeliveryError> {
    let Some(task) = accepting.task else {
        return Ok(Err("unknown_task"));
    };
    request["started_by_task"] = json!(task.to_string());
    let open = known
        .as_ref()
        .filter(|(_, state)| state == "open")
        .and_then(|(n, _)| u64::try_from(*n).ok());
    request["pull_request"] = json!(open);
    match accepting.command {
        "branch.publish" => {
            if let Some(target) = &accepting.target {
                request["publication_target"] = serde_json::to_value(target)?;
            }
        }
        "pull_request.open" => {
            let (title, body) = accepting
                .text
                .clone()
                .ok_or(DeliveryError::InvalidInput("pull request text"))?;
            request["title"] = json!(title);
            request["body"] = json!(body);
            request["draft"] = json!(true);
            let mut retired = super::retired::retired_numbers(pool, task).await?;
            if let Some((n, _)) = known.filter(|_| open.is_none()) {
                retired.extend(u64::try_from(n));
            }
            if !retired.is_empty() {
                request["retired_pull_requests"] = json!(retired);
            }
        }
        "pull_request.await_checks" => {
            accepting.freeze_wait(&mut request, input, now_ms)?;
            // Not pinned to a result head or a frozen target: the checks of
            // the pull request head as it is decide.
            request["result_head"] = Value::Null;
            request.as_object_mut().map(|r| r.remove("check_target"));
        }
        _ => return Ok(Err("unknown_task")),
    }
    Ok(Ok(request))
}

/// Mark the draft pull request a task agent's check run opened ready for
/// review before delivery publishes a result over it; `false` while GitHub
/// has not done so (the step waits). Its description becomes the conclusion
/// of exactly `result`, the result this publication delivers: the draft's
/// own text described no result (task 312c8c59).
async fn ready_checks_draft(
    pool: &PgPool,
    db: &mut PgConnection,
    (delivery, target): (&Delivery, &DeliveryTarget),
    task: Uuid,
    result: Option<Uuid>,
) -> Result<bool, DeliveryError> {
    let draft: Option<i64> = sqlx::query_scalar(
        "SELECT number FROM delivery_pull_requests WHERE task_id=$1 AND checks_draft",
    )
    .bind(task)
    .fetch_optional(&mut *db)
    .await?;
    let Some(number) = draft.and_then(|n| u64::try_from(n).ok()) else {
        return Ok(true);
    };
    if let Some(result) = result {
        let (_, body) = pull_request_text(pool, task, Some(result), None).await?;
        if let Err(error) = delivery
            .forge()
            .describe(&target.github, number, &body)
            .await
        {
            tracing::warn!(%task, pull_request = number, %error,
                "could not describe the check run's draft pull request by its result");
            return Ok(false);
        }
    }
    if let Err(error) = delivery
        .forge()
        .ready_for_review(&target.github, number)
        .await
    {
        tracing::warn!(%task, pull_request = number, %error,
            "could not mark the check run's draft pull request ready");
        return Ok(false);
    }
    sqlx::query("UPDATE delivery_pull_requests SET checks_draft=FALSE WHERE task_id=$1")
        .bind(task)
        .execute(&mut *db)
        .await?;
    Ok(true)
}

impl Accepting<'_> {
    async fn checked_head(
        &self,
        pool: &PgPool,
        request: &Value,
    ) -> Result<Option<String>, DeliveryError> {
        if let (Some((attempt, result)), Some(target)) = (self.result_ids, &self.target) {
            let checked = crate::binding_refs::same_target_sql("request->'check_target'", "$3");
            let head: Option<Option<String>> = sqlx::query_scalar(
                &format!("SELECT request#>>'{{head_evidence,head}}' FROM playbook_host_operations
                 WHERE subject_id=$1 AND command_name='pull_request.await_checks' AND status='passed'
                 AND request->>'result_head'=$2 AND {checked}
                 AND request->>'pull_request'=$4 AND request#>>'{{result_ready,attempt_id}}'=$5
                 AND request#>>'{{result_ready,result_id}}'=$6
                 ORDER BY completed_at_ms DESC,operation_id DESC LIMIT 1")
            )
            .bind(self.task.map(|task| task.to_string()))
            .bind(self.head)
            .bind(serde_json::to_value(target)?)
            .bind(request["pull_request"].as_u64().map(|pr| pr.to_string()))
            .bind(attempt.to_string())
            .bind(result.to_string())
            .fetch_optional(pool)
            .await?;
            if let Some(Some(head)) = head {
                return Ok(Some(head));
            }
        }
        Ok(accepted_head(pool, self.task, self.head).await?)
    }

    fn freeze_wait(
        &self,
        request: &mut Value,
        input: &Value,
        now_ms: i64,
    ) -> Result<(), DeliveryError> {
        request["result_head"] = json!(self.head);
        request["check_target"] = serde_json::to_value(&self.target)?;
        let longest = self
            .longest_check_wait_ms
            .ok_or(DeliveryError::InvalidInput("longest_check_wait_ms"))?;
        let asked = input["deadline_ms"]
            .as_u64()
            .ok_or(DeliveryError::InvalidInput("deadline_ms"))?;
        // Frozen with the request, like the wait, so one operation reads
        // its logs under the limit it was accepted with.
        request["check_log_bytes"] = json!(self.check_log_bytes.unwrap_or(0));
        let wait = i64::try_from(bounded_wait_ms(asked, longest)).unwrap_or(i64::MAX);
        request["deadline_at_ms"] = json!(now_ms.saturating_add(wait));
        request["longest_check_wait_ms"] = json!(longest);
        request["required"] = input["required"].clone();
        request["pr_head_owner_id"] = json!(self.pr_head_owner_id);
        Ok(())
    }
    fn freeze_merge(
        &self,
        request: &mut Value,
        input: &Value,
        known: Option<&(i64, String)>,
        now_ms: i64,
    ) -> Result<Result<(), &'static str>, DeliveryError> {
        let Some(open) = known.filter(|(_, state)| state == "open" || state == "merged") else {
            return Ok(Err("no_pull_request"));
        };
        request["pull_request"] = json!(u64::try_from(open.0).unwrap_or(0));
        request["method"] = input["method"].clone();
        request["expected_head_sha"] = input["expected_head_sha"].clone();
        request["merge_target"] = serde_json::to_value(&self.target)?;
        if request["expected_head_sha"].as_str() != Some(self.head) {
            return Ok(Err("head_changed"));
        }
        if let Some((attempt, result)) = self.result_ids {
            request["attempt_id"] = json!(attempt);
            request["result_id"] = json!(result);
        }
        // Frozen like a check wait, so one merge waits in a queue under the
        // limit it was accepted with.
        let wait = self
            .longest_merge_queue_wait_ms
            .ok_or(DeliveryError::InvalidInput("longest_merge_queue_wait_ms"))?;
        request["queued_since_ms"] = json!(now_ms);
        request["queue_deadline_at_ms"] =
            json!(now_ms.saturating_add(i64::try_from(wait).unwrap_or(i64::MAX)));
        request["check_log_bytes"] = json!(self.check_log_bytes.unwrap_or(0));
        // AQ's own App, so that a queue removal it made can be told apart.
        request["pr_head_owner_id"] = json!(self.pr_head_owner_id);
        Ok(Ok(()))
    }
}
pub struct DueOperations<'a> {
    pub namespace: Uuid,
    pub generation: i64,
    pub commands: &'a [&'a str],
    pub limit: u32,
    pub now_ms: i64,
    /// Settings `delivery-limits.github_poll_interval_ms`: the least time
    /// between two looks at one running check wait or merge.
    pub github_poll_interval_ms: u64,
}
#[derive(Clone, Copy)]
pub struct DeliveryRuntime<'a> {
    pub service: Option<&'a Delivery>,
    pub target: Option<&'a DeliveryTarget>,
}
/// The forge lease recorded by a previous successful publication of this
/// task (including a fast-forward re-lease, `result.publication.re_lease`):
/// the head it published, or the head a recorded refresh moved it to.
pub async fn published_head<'c>(
    db: impl sqlx::PgExecutor<'c>,
    task: Uuid,
) -> Result<Option<String>, sqlx::Error> {
    Ok(sqlx::query_scalar("SELECT COALESCE(r.merged_head,r.from_head,o.head) FROM (SELECT head FROM (SELECT output->>'head' AS head,to_timestamp(completed_at_ms::double precision/1000) AS recorded_at FROM playbook_host_operations WHERE command_name='branch.publish' AND status='published' AND subject_id=$1::text UNION ALL SELECT evidence#>>'{observation,head}',recorded_at FROM retained_publication_recoveries WHERE evidence#>>'{identity,task_id}'=$1::text AND evidence#>>'{observation,state}'='published' UNION ALL SELECT head,recorded_at FROM retained_publication_lease_receipts WHERE task_id=$1) publications ORDER BY recorded_at DESC LIMIT 1) o LEFT JOIN delivery_branch_refreshes r ON r.task_id=$1 AND r.result_head=o.head")
        .bind(task)
        .fetch_optional(db)
        .await?
        .flatten())
}

/// The head the task's pull request is accepted at for result head `result`
/// when a recorded refresh moved it (`None`: the result head itself). The
/// wait step verifies each refreshed head with GitHub before it records it.
pub async fn accepted_head<'c>(
    db: impl sqlx::PgExecutor<'c>,
    task: Option<Uuid>,
    result: &str,
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT COALESCE(merged_head,from_head) FROM delivery_branch_refreshes WHERE task_id=$1 AND result_head=$2")
        .bind(task)
        .bind(result)
        .fetch_optional(db)
        .await
}

// A recorded AQ refresh or renumbering advances the publication. A passed
// check can advance the merge pin when it proves the exact PR head added
// only protected-base merges to that publication.
async fn eligible_merge_head<'c>(
    db: impl sqlx::PgExecutor<'c>,
    (project, task, target): (Uuid, Uuid, &DeliveryTarget),
    result: &str,
    request: &Value,
) -> Result<Option<String>, DeliveryError> {
    let checked = crate::binding_refs::same_target_sql("request->'check_target'", "$5");
    sqlx::query_scalar(&format!(
        "WITH publication AS (
            SELECT (SELECT merged_head FROM delivery_branch_refreshes
                    WHERE project_id=$1 AND task_id=$2 AND repository_id=$3 AND result_head=$4)
                   AS refreshed
         ), checked AS (
            SELECT request->'head_evidence' AS evidence FROM playbook_host_operations
            WHERE subject_id=$2::uuid::text AND command_name='pull_request.await_checks'
              AND status='passed' AND request->>'result_head'=$4 AND {checked}
              AND request->>'pull_request'=$6 AND request#>>'{{result_ready,attempt_id}}'=$7
              AND request#>>'{{result_ready,result_id}}'=$8
              AND request#>>'{{result_ready,project_id}}'=$1::uuid::text
            ORDER BY completed_at_ms DESC,operation_id DESC LIMIT 1
         )
         SELECT COALESCE(
             (SELECT evidence->>'head' FROM checked WHERE evidence->>'published_head'=$4
              AND evidence->>'verified_from'=COALESCE(publication.refreshed,$4)
              AND evidence->'base_merges'>'0'::jsonb AND evidence->'owner_commits'='0'::jsonb),
             publication.refreshed)
         FROM publication"
    ))
    .bind(project)
    .bind(task)
    .bind(target.git.repository_id)
    .bind(result)
    .bind(serde_json::to_value(target)?)
    .bind(request["pull_request"].as_u64().map(|pr| pr.to_string()))
    .bind(request["attempt_id"].as_str())
    .bind(request["result_id"].as_str())
    .fetch_one(db)
    .await
    .map_err(Into::into)
}

/// The request with the refresh recorded for its result head and, for a
/// wait, whether it may ask for one now. A repository refreshes one pull
/// request at a time, oldest queued first: another task's row holds the slot
/// while its pull request is open, its checks have not failed and either its
/// refresh or (queued earlier than this one) its last look is younger than
/// `longest_check_wait_ms`, and no decision on the task came after both. A
/// pending refresh of this task waits for GitHub. Nothing caps refreshes:
/// each needs green checks on the current head (or, for a result a
/// `task.retry` reran while held, `retried`, checks that failed on a head
/// lacking the base's current head) and a (head, base) pair not asked for
/// before, so they are bounded by how often main moves.
async fn with_refresh(
    db: &mut PgConnection,
    request: &Value,
    target: &DeliveryTarget,
    task: Uuid,
    now_ms: i64,
) -> Result<Value, DeliveryError> {
    let mut request = request.clone();
    let Some(result) = request["result_head"].as_str() else {
        return Ok(request);
    };
    let longest = request["longest_check_wait_ms"].as_i64();
    let since = now_ms.saturating_sub(longest.unwrap_or(0));
    type Row = (
        Option<String>,
        Option<String>,
        Option<String>,
        bool,
        bool,
        bool,
    );
    let (from, base, merged, pending, taken, retried): Row = sqlx::query_as(
        "SELECT r.from_head,r.base_head,r.merged_head,
         COALESCE(r.merged_head IS NULL AND r.requested_at_ms>$3,false),
         EXISTS(SELECT 1 FROM delivery_branch_refreshes o JOIN delivery_pull_requests p ON p.task_id=o.task_id
           WHERE o.repository_id=$4 AND o.task_id<>$1 AND p.state='open' AND p.checks_state<>'failed'
           AND (o.requested_at_ms>$3 OR (o.seen_at_ms>$3
             AND (o.queued_at_ms,o.task_id)<(COALESCE(r.queued_at_ms,$5),$1)))
           AND NOT EXISTS(SELECT 1 FROM delivery_decisions d WHERE d.task_id=o.task_id
             AND d.decided_at_ms>=GREATEST(o.seen_at_ms,COALESCE(o.requested_at_ms,0)))),
         -- Task d5ee42e1: task.retry reran this held result (migration 0388; read
         -- through to_jsonb so that an older schema reads no retry).
         EXISTS(SELECT 1 FROM delivery_decisions d WHERE d.result_id=$6 AND d.task_id=$1
           AND d.decision='held' AND to_jsonb(d)->>'retried_at_ms' IS NOT NULL)
         FROM (SELECT $1::uuid AS task_id) t
         LEFT JOIN delivery_branch_refreshes r ON r.task_id=t.task_id AND r.result_head=$2",
    )
    .bind(task)
    .bind(result)
    .bind(since)
    .bind(target.git.repository_id)
    .bind(now_ms)
    .bind(request_uuid(&request["result_ready"], "result_id"))
    .fetch_one(db)
    .await?;
    let allow = !pending && !taken;
    request["refresh"] = json!({
        "from": from, "base": base, "merged": merged, "allow": longest.map(|_| allow),
        "retried": retried,
    });
    Ok(request)
}

/// Keeps what a wait did to its refresh: its place in the queue, a new
/// request (this task's slot) or GitHub's merge commit of it, checked
/// against its parents.
pub(super) async fn record_refresh(
    db: &mut PgConnection,
    result: &str,
    (project, task, target): (Uuid, Uuid, &DeliveryTarget),
    refreshed: &Refreshed,
    now_ms: i64,
) -> Result<(), DeliveryError> {
    let repository = target.git.repository_id;
    match refreshed {
        Refreshed::Queued(head) => sqlx::query("INSERT INTO delivery_branch_refreshes(task_id,project_id,repository_id,result_head,from_head,refreshes,queued_at_ms,seen_at_ms) VALUES($1,$2,$3,$4,$5,0,$6,$6) \
             ON CONFLICT(task_id) DO UPDATE SET seen_at_ms=$6")
            .bind(task).bind(project).bind(repository).bind(result).bind(head).bind(now_ms),
        Refreshed::Requested { from, base } => sqlx::query("INSERT INTO delivery_branch_refreshes(task_id,project_id,repository_id,result_head,from_head,base_head,refreshes,queued_at_ms,seen_at_ms,requested_at_ms) VALUES($1,$2,$3,$4,$5,$6,1,$7,$7,$7) \
             ON CONFLICT(task_id) DO UPDATE SET project_id=$2,repository_id=$3,result_head=$4,from_head=$5,base_head=$6,merged_head=NULL,seen_at_ms=$7,requested_at_ms=$7, \
             queued_at_ms=CASE WHEN delivery_branch_refreshes.result_head=$4 THEN delivery_branch_refreshes.queued_at_ms ELSE $7 END, \
             refreshes=CASE WHEN delivery_branch_refreshes.result_head=$4 THEN LEAST(delivery_branch_refreshes.refreshes+1,1000) ELSE 1 END")
            .bind(task).bind(project).bind(repository).bind(result).bind(from).bind(base).bind(now_ms),
        Refreshed::Merged(head) => sqlx::query("UPDATE delivery_branch_refreshes SET merged_head=$3 WHERE task_id=$1 AND result_head=$2 AND merged_head IS NULL")
            .bind(task).bind(result).bind(head),
        // A renumbering is a refresh that is already merged: the forge branch is at `head`.
        Refreshed::Renumbered { from, base, head } => sqlx::query("INSERT INTO delivery_branch_refreshes(task_id,project_id,repository_id,result_head,from_head,base_head,merged_head,refreshes,queued_at_ms,seen_at_ms,requested_at_ms) VALUES($1,$2,$3,$4,$5,$6,$7,1,$8,$8,$8) \
             ON CONFLICT(task_id) DO UPDATE SET project_id=$2,repository_id=$3,result_head=$4,from_head=$5,base_head=$6,merged_head=$7,seen_at_ms=$8,requested_at_ms=$8, \
             queued_at_ms=CASE WHEN delivery_branch_refreshes.result_head=$4 THEN delivery_branch_refreshes.queued_at_ms ELSE $8 END, \
             refreshes=CASE WHEN delivery_branch_refreshes.result_head=$4 THEN LEAST(delivery_branch_refreshes.refreshes+1,1000) ELSE 1 END")
            .bind(task).bind(project).bind(repository).bind(result).bind(from).bind(base).bind(head).bind(now_ms),
    }
    .execute(db)
    .await?;
    Ok(())
}

/// Marks at most `limit` running operations of `commands` in one namespace
/// generation as looked at now, the least recently looked at first, and
/// returns them: the driver's bounded pass. A check wait or merge that was
/// looked at less than `github_poll_interval_ms` ago is not due: each look
/// costs several GitHub requests, and a look every pass spends the GitHub
/// App's hourly budget, after which every read fails until it resets.
pub async fn due_operations(
    conn: &mut PgConnection,
    pass: DueOperations<'_>,
) -> Result<Vec<Uuid>, sqlx::Error> {
    let DueOperations {
        namespace,
        generation,
        commands,
        limit,
        now_ms,
        github_poll_interval_ms,
    } = pass;
    let polled_before =
        now_ms.saturating_sub(i64::try_from(github_poll_interval_ms).unwrap_or(i64::MAX));
    let commands: Vec<String> = commands.iter().map(|c| c.to_string()).collect();
    sqlx::query_scalar("UPDATE playbook_host_operations SET observed_at_ms=$4 WHERE operation_id IN (SELECT operation_id FROM playbook_host_operations WHERE namespace_id=$1 AND generation=$2 AND command_name=ANY($5) AND status='running' AND (command_name NOT IN ('pull_request.await_checks','pull_request.merge') OR observed_at_ms IS NULL OR observed_at_ms<=$6) ORDER BY COALESCE(observed_at_ms,created_at_ms),operation_id LIMIT $3) RETURNING operation_id")
        .bind(namespace)
        .bind(generation)
        .bind(i64::from(limit))
        .bind(now_ms)
        .bind(&commands)
        .bind(polled_before)
        .fetch_all(conn)
        .await
}

/// One step of a running operation from its frozen `request`: the command's
/// one completion, or `None` while it runs. `target` is where the project's
/// work is delivered (`None`: no longer bound), `delivery` the commands
/// (`None`: no forge or no central git configured). The pull request each
/// step sees and the head a sync finds are recorded for `work.read`. `db` is
/// the caller's transaction for this step: branch refreshes are decided and
/// recorded in it under a per-repository lock.
pub async fn run_step(
    pool: &PgPool,
    db: &mut PgConnection,
    runtime: DeliveryRuntime<'_>,
    frozen: FrozenCommand<'_>,
    now_ms: i64,
) -> Result<Option<Completion>, DeliveryError> {
    let FrozenCommand {
        operation,
        name: command,
        request,
        ..
    } = frozen;
    let DeliveryRuntime {
        service: delivery,
        target,
    } = runtime;
    let request = &crate::binding_refs::rebased(&mut *db, request, target).await?;
    let frozen = FrozenCommand { request, ..frozen };
    let project = request_uuid(request, "project").ok_or(DeliveryError::InvalidInput("project"))?;
    let task = request_uuid(request, "task");
    let step = match (command, target, delivery) {
        ("pull_request.merge", _, _) => {
            let task = task.ok_or(DeliveryError::InvalidInput("task"))?;
            MergeStep {
                frozen,
                project,
                task,
                now_ms,
            }
            .run(pool, db, runtime)
            .await?
        }
        // A disabled project has no target. Losing access to a previously
        // pinned PR cannot tell us it closed. Like a changed binding, wait
        // for the original target to return or the frozen deadline to pass.
        ("pull_request.await_checks", None, _)
            if request["pull_request"].is_u64() && request["check_target"].is_object() =>
        {
            None
        }
        (_, None, _) => Some(without_target(command)),
        (_, Some(_), None) => without_delivery(command),
        (_, Some(target), Some(delivery)) => {
            let checks_run = request["started_by_task"].is_string();
            if command == "branch.publish"
                && !checks_run
                && let Some(task) = task
                && !ready_checks_draft(
                    pool,
                    db,
                    (delivery, target),
                    task,
                    request_uuid(&request["result_ready"], "result_id"),
                )
                .await?
            {
                return Ok(None);
            }
            let report = request_uuid(&request["result_ready"], "result_id");
            let explicit = match (command, report) {
                ("branch.publish", Some(report)) => {
                    retained_publication::explicit_dispatch(db, report).await?
                }
                _ => false,
            };
            if matches!(command, "branch.publish" | "branch.renumber_migrations")
                && !explicit
                && let (Some(task), Some(attempt), Some(report)) = (
                    task,
                    request_uuid(&request["result_ready"], "attempt_id"),
                    report,
                )
            {
                let mut blocked = match result_guard::hold_if_protected(
                    db,
                    (task, attempt, report),
                    Some((delivery, target)),
                    now_ms,
                )
                .await
                {
                    Ok(Some(reason)) => Some(result_guard::completion(reason)),
                    Err(DeliveryError::Transport) => Some(Completion::refused("unreachable")),
                    Err(error) => return Err(error),
                    Ok(None) => None,
                };
                if let Some(completion) = &mut blocked {
                    if command == "branch.publish"
                        && !retained_publication::dispatched(&mut *db, operation, report).await?
                    {
                        // Preserve first-dispatch eligibility for an explicit
                        // publication request of the held result.
                        completion.detail = completion.diagnostic.map(str::to_owned);
                        completion.diagnostic = Some("publication_not_dispatched");
                    }
                    return Ok(blocked);
                }
            }
            let admitted = if command == "branch.publish" && !checks_run {
                // A target frozen before a change of Home source approvals only
                // is still this target (task d4894acd).
                if let Some(frozen) = request.get("publication_target")
                    && !crate::binding_refs::same_target(&mut *db, frozen, target).await?
                {
                    return Ok(Some(Completion::refused("no_branch")));
                }
                let identity =
                    crate::retained_publication::validate_target(pool, frozen, target).await?;
                if crate::retained_publication::dispatched(pool, operation, identity.report_id)
                    .await?
                {
                    if let Some(Step::Done(completion)) =
                        retained_publication::resume::waiting_upload(
                            db, delivery, target, &identity, frozen,
                        )
                        .await?
                    {
                        return Ok(Some(completion));
                    }
                    return Ok(Some(
                        crate::retained_publication::recover_step(
                            pool, db, delivery, target, frozen, now_ms,
                        )
                        .await?,
                    ));
                }
                Some(identity)
            } else {
                None
            };
            let refreshing = matches!(command, "pull_request.await_checks" | "branch.publish");
            // Whether this step may decide and record a branch refresh.
            let mut refresh_slot = true;
            let with = match task.filter(|_| refreshing && !checks_run) {
                Some(task) => {
                    // Waits of one repository decide and record their refreshes one at a time.
                    refresh_slot = lock_refresh(db, target).await?;
                    if !refresh_slot && command == "branch.publish" {
                        return Ok(None);
                    }
                    let mut prepared = with_refresh(db, request, target, task, now_ms).await?;
                    if !refresh_slot && prepared["refresh"]["allow"].is_boolean() {
                        // Task 22a14ccd: a wait that yields the refresh slot
                        // still looks at its pull request and its deadline.
                        // Returning before the look kept a green wait running
                        // for as long as the slot stayed contended, and its
                        // result was never merged. It asks for no refresh.
                        prepared["refresh"]["allow"] = json!(false);
                    }
                    Some(prepared)
                }
                // A custom playbook can call the legacy command directly.
                // Only enable the additional repository hook for a project
                // that explicitly selected it in Settings.
                None if command == "branch.renumber_migrations" => {
                    let mut prepared = request.clone();
                    let enabled: bool = sqlx::query_scalar(
                        "SELECT EXISTS(SELECT FROM scoped_playbook_settings WHERE key=$1 AND value='true'::jsonb)"
                    ).bind(format!("project.{project}.delivery.renumber_migrations"))
                        .fetch_one(&mut *db).await?;
                    prepared["version_tool_enabled"] = json!(enabled);
                    Some(prepared)
                }
                None => None,
            };
            let prepared = FrozenCommand::new(operation, command, with.as_ref().unwrap_or(request));
            let run = if let Some(identity) = admitted {
                let step = if let Some(mut step) = prepared.branch_preflight(delivery, target).await
                {
                    // Only a terminal read-only refusal proves this request
                    // never reached Git. Historical/uncertain requests remain fenced.
                    if let Step::Done(completion) = &mut step
                        && completion.outcome == "refused"
                    {
                        completion.diagnostic = Some("publication_not_dispatched");
                        if let Some(reason) = completion.output["reason"].as_str() {
                            super::retired::hold_repeated_refusal(
                                pool,
                                db,
                                (operation, request),
                                reason,
                                now_ms,
                            )
                            .await?;
                        }
                    }
                    step
                } else if let Err(step) = identity.prepare_source(delivery, target).await {
                    step
                } else if !explicit
                    && request["expected_old"].is_string()
                    && result_guard::owner_draft(delivery, target, identity.task_id).await?
                {
                    result_guard::record_hold(
                        db,
                        identity.task_id,
                        identity.report_id,
                        result_guard::OWNER_DRAFT,
                        now_ms,
                    )
                    .await?;
                    Step::Done(retained_publication::pre_dispatch_refusal(
                        result_guard::OWNER_DRAFT,
                    ))
                } else if let Some(step) = crate::queue_lock::before_dispatch(
                    db,
                    (delivery, target),
                    &identity.queue_publication(operation, request, explicit),
                    now_ms,
                )
                .await?
                {
                    // Task 36719f1d: GitHub refuses pushes to a queued pull
                    // request's branch. Dequeue a superseded head or hold.
                    step
                } else if !crate::retained_publication::reserve(pool, frozen, target).await? {
                    Step::Done(
                        crate::retained_publication::recover_step(
                            pool, db, delivery, target, frozen, now_ms,
                        )
                        .await?,
                    )
                } else {
                    let mut step = delivery
                        .branch_publish_from(
                            TaskOperation::new(operation, target, identity.task_id),
                            request["expected_old"].as_str(),
                            request["result_head"].as_str(),
                            identity.candidate(),
                        )
                        .await;
                    if let Step::Done(completion) = &mut step {
                        crate::queue_lock::classify_refusal(
                            db,
                            (delivery, target),
                            &identity.queue_publication(operation, request, explicit),
                            completion,
                            now_ms,
                        )
                        .await?;
                    }
                    step
                };
                Run {
                    step: Some(step),
                    observed: None,
                    refreshed: None,
                }
            } else {
                delivery
                    .step(prepared, target, now_ms)
                    .await
                    .ok_or(DeliveryError::InvalidInput("request"))?
            };
            if command == "branch.renumber_migrations"
                && let Some(Step::Done(answer)) = &run.step
                && answer.diagnostic == Some(result_guard::OWNER_DRAFT)
                && let (Some(task), Some(report)) =
                    (task, request_uuid(&request["result_ready"], "result_id"))
            {
                result_guard::record_hold(db, task, report, result_guard::OWNER_DRAFT, now_ms)
                    .await?;
            }
            if let (Some(task), Some(refreshed)) = (task, &run.refreshed)
                // Without the slot only GitHub's verified merge of an earlier
                // refresh is kept: the merge pins its head. A place in the
                // queue is left to the wait that holds the slot.
                && (refresh_slot || matches!(refreshed, Refreshed::Merged(_)))
            {
                let result = request["result_head"]
                    .as_str()
                    .ok_or(DeliveryError::InvalidInput("result_head"))?;
                record_refresh(db, result, (project, task, target), refreshed, now_ms).await?;
            }
            if let (Some(task), Some(seen)) = (task, &run.observed) {
                // A wait polls its frozen PR number. If a newer PR replaced it,
                // the old observation must not replace the current row.
                record_pull_request(pool, task, seen, now_ms, true).await?;
            }
            if command == "pull_request.await_checks"
                && request.get("check_target") == Some(&serde_json::to_value(target)?)
                && let Some(task) = task
            {
                super::work_observation::checks(
                    db,
                    frozen,
                    TaskOperation::new(operation, target, task),
                    delivery,
                    run.observed.as_ref(),
                    now_ms,
                )
                .await;
            }
            run.step
        }
    };
    let Some(step) = completed_step(step, frozen, now_ms) else {
        return Ok(None);
    };
    let Step::Done(mut completion) = step else {
        return Ok(None);
    };
    if let Some(class) = completion.rejection_class {
        // Task 36719f1d: the bounded class of a refused push stays with the
        // publication record; the answer note keeps its exact diagnostic.
        sqlx::query("UPDATE playbook_host_operations SET request=request||jsonb_build_object('rejection_class',$2::text) WHERE operation_id=$1 AND status='running'")
            .bind(operation)
            .bind(class)
            .execute(&mut *db)
            .await?;
    }
    if command == "pull_request.await_checks" {
        let evidence = match &completion.head_evidence {
            Some(evidence) => json!({"head_evidence":evidence}),
            None => json!({}),
        };
        sqlx::query("UPDATE playbook_host_operations SET request=(request-'head_evidence')||$2 WHERE operation_id=$1 AND status='running'")
            .bind(operation)
            .bind(evidence)
            .execute(&mut *db)
            .await?;
    }
    if command == "pull_request.open"
        && completion.output["reason"] == "not_published"
        && let (Some(target), Some(report)) =
            (target, request_uuid(&request["result_ready"], "result_id"))
        && (retained_publication::published_result(db, report, PublicationRead::AtTarget(target))
            .await?
            .is_some()
            || retained_publication::dispatched(&mut *db, operation, report).await?)
    {
        // A missing forge ref can follow a completed publication. An unreceipted
        // dispatch can also still land. Neither is a reason to publish again.
        completion = Completion::pull_request_validation_failed();
    }
    if let (Some(task), Some(seen)) = (task, &completion.pull_request) {
        record_pull_request(pool, task, seen, now_ms, false).await?;
        if command == "pull_request.open" && request["draft"] == true {
            sqlx::query("UPDATE delivery_pull_requests SET checks_draft=TRUE WHERE task_id=$1 AND number=$2")
                .bind(task)
                .bind(i64::try_from(seen.number).unwrap_or(0))
                .execute(pool)
                .await?;
        }
    }
    // A close or the publication of another head ends the branch's refresh.
    // A merge keeps it, so that a replay still accepts the merged head;
    // `work.complete` deletes it.
    if let ("pull_request.close", "closed") | ("branch.publish", "published") =
        (command, completion.outcome)
    {
        sqlx::query("DELETE FROM delivery_branch_refreshes WHERE task_id=$1 AND result_head IS DISTINCT FROM $2")
            .bind(task)
            .bind(completion.output["head"].as_str().filter(|_| command == "branch.publish"))
            .execute(pool)
            .await?;
    }
    if let Some(head) = completion.output["head"]
        .as_str()
        .filter(|_| command == "main.sync")
    {
        record_main_head(pool, project, head, now_ms).await?;
    }
    Ok(Some(completion))
}

fn completed_step(step: Option<Step>, frozen: FrozenCommand<'_>, now_ms: i64) -> Option<Step> {
    let FrozenCommand {
        name: command,
        request,
        ..
    } = frozen;
    // A check wait with no forge keeps waiting until its deadline.
    match (step, request["deadline_at_ms"].as_i64()) {
        (Some(step), _) => Some(step),
        (None, Some(at)) if command == "pull_request.await_checks" && now_ms >= at => {
            Some(Step::Done(Completion::new("timeout", json!({}))))
        }
        (None, _) => None,
    }
}
fn request_uuid(request: &Value, field: &str) -> Option<Uuid> {
    request[field]
        .as_str()
        .and_then(|id| Uuid::parse_str(id).ok())
}

/// Whether `project` is paused (`project.pause`): a mechanism of the project's
/// binding row, read where the merge is decided.
async fn project_paused(pool: &PgPool, project: Uuid) -> Result<bool, DeliveryError> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM project_execution_bindings WHERE project_id=$1 AND paused IS NOT NULL)",
    )
    .bind(project)
    .fetch_one(pool)
    .await?)
}

async fn lock_refresh(db: &mut PgConnection, target: &DeliveryTarget) -> Result<bool, sqlx::Error> {
    // Yield to the lock holder so it can still get the connection that
    // commits its dispatch reservation independently of this step.
    sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(hashtextextended($1,0))")
        .bind(format!("aq.delivery.refresh/{}", target.git.repository_id))
        .fetch_one(db)
        .await
}

pub(super) struct MergeStep<'a> {
    pub(super) frozen: FrozenCommand<'a>,
    pub(super) project: Uuid,
    pub(super) task: Uuid,
    pub(super) now_ms: i64,
}
struct MergeEvidence<'a> {
    current: &'a Value,
    number: i64,
    head: &'a str,
    sha: String,
}
impl MergeStep<'_> {
    /// The result head and the pull request head the merge is pinned to.
    fn heads(&self) -> Result<(&str, &str), DeliveryError> {
        let request = self.frozen.request;
        let result = request["expected_head_sha"]
            .as_str()
            .ok_or(DeliveryError::InvalidInput("expected_head_sha"))?;
        Ok((
            result,
            request["pull_request_head"].as_str().unwrap_or(result),
        ))
    }
    async fn run(
        &self,
        pool: &PgPool,
        db: &mut PgConnection,
        runtime: DeliveryRuntime<'_>,
    ) -> Result<Option<Step>, DeliveryError> {
        let FrozenCommand {
            operation, request, ..
        } = self.frozen;

        let Some(pr) = request["pull_request"].as_u64() else {
            return Ok(Some(Step::Done(Completion::refused("no_pull_request"))));
        };
        let number = i64::try_from(pr).map_err(|_| DeliveryError::InvalidInput("number"))?;
        let current = serde_json::to_value(runtime.target)?;
        if let Some(target) = runtime.target
            && !lock_refresh(db, target).await?
        {
            return Ok(None);
        }
        let mut retained: Option<(Value, String)> = sqlx::query_as(
            "SELECT target,merge_sha FROM delivery_merge_evidence WHERE operation_id=$1",
        )
        .bind(operation)
        .fetch_optional(&mut *db)
        .await?;
        if let (Some((merged, _)), Some(target)) = (&mut retained, runtime.target)
            && crate::binding_refs::same_target(&mut *db, merged, target).await?
        {
            *merged = current.clone();
        }
        let (delivery, target) = match self.runtime(runtime, retained.as_ref(), &current) {
            std::ops::ControlFlow::Continue(pair) => pair,
            std::ops::ControlFlow::Break(step) => return Ok(step),
        };
        // A paused project runs no merge: the step waits, and the merge is
        // sent only after the project is resumed. A merge already recorded
        // finishes its cleanup.

        if retained.is_none() && project_paused(pool, self.project).await? {
            return Ok(Some(Step::Retry("project paused".into())));
        }
        let (result, frozen_pin) = self.heads()?;
        let mut recovery = QueueRecovery {
            merge: self,
            delivery,
            target,
            number: pr,
            identity: &current,
            result,
            observation: MergeObservation::default(),
        };
        let approval = if self.frozen.hold_approved {
            let result = request_uuid(request, "result_id")
                .ok_or(DeliveryError::InvalidInput("approved result_id"))?;
            Some(crate::admission_holds::QueueApproval {
                task: crate::admission_holds::Task {
                    project: self.project,
                    task: self.task,
                },
                result,
                pull_request: number,
                head: frozen_pin.to_owned(),
            })
        } else {
            None
        };
        let recorded = if approval.is_some() {
            None
        } else {
            recovery.load(db).await?
        };
        if request["result_ready"].is_object() {
            recovery.observation.dispatch = Some(crate::admission_holds::MergeDispatch {
                pool: pool.clone(),
                operation,
                now_ms: self.now_ms,
                approval,
            });
        }
        let pin = match &recorded {
            Some((
                _,
                sqlx::types::Json(
                    Recovery::Refreshed { head, .. } | Recovery::Requeued { head, .. },
                ),
            )) => head.as_str(),
            Some((
                _,
                sqlx::types::Json(
                    Recovery::RetryReady { from, .. }
                    | Recovery::Retrying { from, .. }
                    | Recovery::Refreshing { from, .. },
                ),
            )) => from.as_str(),
            _ => frozen_pin,
        };

        if retained.is_none() {
            let eligible =
                eligible_merge_head(&mut *db, (self.project, self.task, target), result, request)
                    .await?;
            // Refreshing only observes the reserved update. The updated
            // head must be recorded before recovery may enqueue it.
            let observing_refresh = matches!(
                &recorded,
                Some((_, sqlx::types::Json(Recovery::Refreshing { .. })))
            );
            if !observing_refresh && pin != eligible.as_deref().unwrap_or(result) {
                return Ok(Some(Step::Done(Completion::merge_head_changed())));
            }
            let method = request["method"]
                .as_str()
                .ok_or(DeliveryError::InvalidInput("method"))?;
            let guard = MergeGuard {
                method: merge_method(method),
                expected_head: pin,
                result_head: Some(result),
                queue: self.frozen.queue_wait(self.now_ms, pin),
                check_log_bytes: request["check_log_bytes"].as_u64().unwrap_or(0),
            };
            let outcome = recovery.advance(pool, guard, recorded.as_ref()).await?;
            super::work_observation::merge(
                db,
                self.frozen,
                (TaskOperation::new(operation, target, self.task), pin),
                delivery,
                &recovery.observation,
                &outcome,
                self.now_ms,
            )
            .await;
            let sha = match outcome {
                super::MergeAttempt::Confirmed(sha) => sha,
                super::MergeAttempt::Unconfirmed(step) => return Ok(Some(step)),
                super::MergeAttempt::Enqueued(enqueued_at_ms) => {
                    self.record_enqueue(pool, (pr, pin), enqueued_at_ms).await?;
                    return Ok(Some(Step::Retry("enqueued in the merge queue".into())));
                }
                _ => return Err(DeliveryError::Protocol),
            };
            let evidence = MergeEvidence {
                number,
                current: &current,
                head: result,
                sha,
            };
            if !self.record(pool, target, evidence).await? {
                return Ok(None);
            }
        }

        if let Err(error) = delivery
            .observe_default_branch(pool, self.project, target, self.now_ms)
            .await
        {
            tracing::warn!(project = %self.project, forge_error_class = error.forge_class(), %error,
                "post-merge default branch checks deferred");
        }
        let repair_head: Option<String> = sqlx::query_scalar(
            "SELECT to_jsonb(r)->>'repair_head' FROM delivery_branch_refreshes r
             WHERE task_id=$1 AND project_id=$2 AND repository_id=$3 AND result_head=$4",
        )
        .bind(self.task)
        .bind(self.project)
        .bind(target.git.repository_id)
        .bind(result)
        .fetch_optional(db)
        .await?
        .flatten();
        Ok(Some(
            delivery
                .finish_merge(
                    TaskOperation::new(operation, target, self.task),
                    pr,
                    (repair_head.as_deref().unwrap_or(result), pin),
                )
                .await,
        ))
    }

    fn runtime<'a>(
        &self,
        runtime: DeliveryRuntime<'a>,
        retained: Option<&(Value, String)>,
        current: &Value,
    ) -> std::ops::ControlFlow<Option<Step>, (&'a Delivery, &'a DeliveryTarget)> {
        use std::ops::ControlFlow::{Break, Continue};
        const MERGE: &str = "pull_request.merge";
        let request = self.frozen.request;
        let DeliveryRuntime {
            service: delivery,
            target,
        } = runtime;
        if request.get("merge_target") == Some(&Value::Null) {
            return Break(Some(without_target(MERGE)));
        }
        // Keep cleanup tied to the repository that merged, including old intents.
        let frozen = retained
            .map(|(target, _)| target)
            .or(request.get("merge_target"));
        if frozen.is_some_and(|target| target != current) {
            return Break(None);
        }
        let Some(target) = target else {
            return Break(Some(without_target(MERGE)));
        };
        let Some(delivery) = delivery else {
            return Break(if retained.is_some() {
                None
            } else {
                without_delivery(MERGE)
            });
        };
        Continue((delivery, target))
    }
    /// Keeps this operation's own enqueue with the operation, so that it
    /// survives a restart: GitHub's enqueue time for the entry at exactly the
    /// pinned head. Later looks count queue events from it on GitHub's clock
    /// ([`FrozenCommand::queue_wait`]) and prove a removal of that entry by
    /// AQ's App to be AQ's own.
    async fn record_enqueue(
        &self,
        pool: &PgPool,
        (pr, head): (u64, &str),
        enqueued_at_ms: i64,
    ) -> Result<(), DeliveryError> {
        let operation = self.frozen.operation;
        let record = json!({
            "operation": operation,
            "pull_request": pr,
            "head": head,
            "enqueued_at_ms": enqueued_at_ms,
            "recorded_at_ms": self.now_ms,
        });
        sqlx::query("UPDATE playbook_host_operations SET request=request||jsonb_build_object('queue_enqueue',$2::jsonb) WHERE operation_id=$1 AND status='running'")
            .bind(operation)
            .bind(record)
            .execute(pool)
            .await?;
        Ok(())
    }
    async fn record(
        &self,
        pool: &PgPool,
        target: &DeliveryTarget,
        evidence: MergeEvidence<'_>,
    ) -> Result<bool, DeliveryError> {
        let FrozenCommand {
            operation, request, ..
        } = self.frozen;
        let MergeEvidence {
            current,
            number,
            head,
            sha,
        } = evidence;
        let result = request_uuid(request, "result_id");
        // A replayed merge of a result's already merged pull request (a held
        // result brought back into delivery) records nothing again: the
        // result's merge is recorded once, by the operation that saw it first.
        if result.is_some() {
            let recorded: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM delivery_merge_evidence \
                 WHERE result_id=$1 AND task_id=$2 AND pull_request=$3 AND merge_sha=$4 AND operation_id<>$5)",
            )
            .bind(result)
            .bind(self.task)
            .bind(number)
            .bind(&sha)
            .bind(operation)
            .fetch_one(pool)
            .await?;
            if recorded {
                return Ok(true);
            }
        }
        // Commit the merge before the separately retryable branch deletion.
        let inserted = sqlx::query(
            "INSERT INTO delivery_merge_evidence(\
             operation_id,project_id,task_id,attempt_id,result_id,pull_request,target,\
             target_ref,expected_head_sha,merge_sha,observed_at_ms) \
             VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11) ON CONFLICT(operation_id) DO NOTHING",
        )
        .bind(operation)
        .bind(self.project)
        .bind(self.task)
        .bind(request_uuid(request, "attempt_id"))
        .bind(result)
        .bind(number)
        .bind(current)
        .bind(target.main_ref())
        .bind(head)
        .bind(sha)
        .bind(self.now_ms)
        .execute(pool)
        .await?;
        Ok(inserted.rows_affected() != 0)
    }
}
/// The pull request as the last command left it (`work.read`
/// `pull_request`). A command that did not read the url leaves the stored one.
async fn record_pull_request(
    pool: &PgPool,
    task: Uuid,
    seen: &PullRequestObserved,
    now_ms: i64,
    preserve_other_number: bool,
) -> Result<(), DeliveryError> {
    let number = i64::try_from(seen.number).map_err(|_| DeliveryError::InvalidInput("number"))?;
    let failed = json!(seen.checks_failed);
    // The log tail replaces the last one with each look, so it rolls with the
    // pull request row and never outlives the head it was read for.
    let (log_head, log_tail) = match &seen.checks_log {
        Some(log) => (Some(log.head.as_str()), Some(log.tail.as_str())),
        None => (None, None),
    };
    // The head `checks_state` was evaluated on; none when this command did not evaluate checks.
    let checks_head = seen.checks_head.as_deref();
    let query = match &seen.url {
        Some(url) => sqlx::query("INSERT INTO delivery_pull_requests(task_id,number,url,state,mergeable,checks_state,checks_failed,checks_head,checks_log_head,checks_log_tail,updated_at_ms) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11) ON CONFLICT(task_id) DO UPDATE SET number=$2,url=$3,state=$4,mergeable=$5,checks_state=$6,checks_failed=$7,checks_head=$8,checks_log_head=$9,checks_log_tail=$10,updated_at_ms=$11 WHERE NOT $12 OR delivery_pull_requests.number=EXCLUDED.number")
            .bind(task).bind(number).bind(url.clone()).bind(seen.state).bind(seen.mergeable).bind(seen.checks_state).bind(failed).bind(checks_head).bind(log_head).bind(log_tail).bind(now_ms).bind(preserve_other_number),
        None => sqlx::query("UPDATE delivery_pull_requests SET state=$3,mergeable=$4,checks_state=$5,checks_failed=$6,checks_head=$7,checks_log_head=$8,checks_log_tail=$9,updated_at_ms=$10 WHERE task_id=$1 AND number=$2")
            .bind(task).bind(number).bind(seen.state).bind(seen.mergeable).bind(seen.checks_state).bind(failed).bind(checks_head).bind(log_head).bind(log_tail).bind(now_ms),
    };
    query.execute(pool).await?;
    Ok(())
}

/// The commit main points at after a sync (`work.read` `main_head`).
async fn record_main_head(
    pool: &PgPool,
    project: Uuid,
    head: &str,
    now_ms: i64,
) -> Result<(), DeliveryError> {
    if head.len() != 40 || !super::object_id(head) {
        return Ok(());
    }
    sqlx::query("INSERT INTO delivery_main_heads(project_id,head,observed_at_ms) VALUES($1,$2,$3) ON CONFLICT(project_id) DO UPDATE SET head=$2,observed_at_ms=$3")
        .bind(project)
        .bind(head)
        .bind(now_ms)
        .execute(pool)
        .await?;
    Ok(())
}
