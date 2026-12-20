//! The owner or global supervisor can close, dequeue, or enqueue a pull
//! request of a project's onboarded repository, giving a reason.
//!
//! The forge call uses delivery's GitHub App installation token, which never
//! leaves the server: the supervisor's `gh` proxy and its credential profile
//! are not involved. A project supervisor is refused (the bridge already
//! refuses it, since the path names no project of its own). Each call writes a
//! `command_audit` row with the reason and the forge's answer, allowed or
//! refused. Close and dequeue settle backing AQ publication waits through
//! [`aq_delivery::pull_request_interventions::settle`] and keep receipts in
//! task delivery history. Successful operations replay their receipt by ID.
use crate::{AppState, authz::RequireOwner, error::AppError, error::db};
use aq_delivery::GitHubAdapter;
use aq_delivery::github::{GitHubApiError, GitHubApp};
use aq_delivery::pull_request_interventions::{self as interventions, Receipt};
use axum::{Json, Router, extract::State, routing::post};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

const REASON_CHARS: usize = 2048;

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/pull-requests/close", post(close))
        .route("/api/pull-requests/dequeue", post(dequeue))
        .route("/api/pull-requests/enqueue", post(enqueue))
}

/// The body the routes take (the command surface adds the outer
/// `operation_id` and `reason`).
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub operation_id: Uuid,
    pub project_id: Uuid,
    /// The pull request number in the project's onboarded repository.
    pub number: u64,
    /// Why; required, recorded in the audit log and the receipt. A missing
    /// reason is the same 400 as an empty one.
    #[serde(default)]
    pub reason: String,
    /// Required for enqueue.
    pub expected_head_sha: Option<String>,
}

#[derive(Clone, Copy)]
enum Action<'a> {
    Stop(interventions::Action),
    Enqueue(&'a str),
}
impl Action<'_> {
    fn as_str(self) -> &'static str {
        match self {
            Self::Stop(action) => action.as_str(),
            Self::Enqueue(_) => "enqueue",
        }
    }
}

/// Who asks: the owner, or the global supervisor acting as the owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Caller {
    pub kind: &'static str,
    pub id: Uuid,
}

async fn close(
    State(state): State<AppState>,
    RequireOwner(owner): RequireOwner,
    Json(request): Json<Request>,
) -> Result<Json<Value>, AppError> {
    serve(
        &state,
        owner.id,
        Action::Stop(interventions::Action::Close),
        &request,
    )
    .await
}

async fn dequeue(
    State(state): State<AppState>,
    RequireOwner(owner): RequireOwner,
    Json(request): Json<Request>,
) -> Result<Json<Value>, AppError> {
    serve(
        &state,
        owner.id,
        Action::Stop(interventions::Action::Dequeue),
        &request,
    )
    .await
}

async fn enqueue(
    State(state): State<AppState>,
    RequireOwner(owner): RequireOwner,
    Json(request): Json<Request>,
) -> Result<Json<Value>, AppError> {
    let head = request
        .expected_head_sha
        .as_deref()
        .filter(|head| {
            matches!(head.len(), 40 | 64)
                && head.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        })
        .ok_or_else(|| {
            AppError::BadRequest("enqueue requires a full lowercase expected_head_sha".into())
        })?;
    serve(&state, owner.id, Action::Enqueue(head), &request).await
}

async fn serve(
    state: &AppState,
    owner: Uuid,
    action: Action<'_>,
    request: &Request,
) -> Result<Json<Value>, AppError> {
    let caller = match aq_supervisor_control::read::acting_supervisor() {
        // A project supervisor cannot intervene: the bridge refuses
        // it first, and this keeps the rule if that ever changes.
        Some(s) if s.project_id.is_some() => {
            return Err(AppError::Forbidden(
                "only the owner or the global supervisor can intervene on a pull request".into(),
            ));
        }
        Some(s) => Caller {
            kind: "supervisor",
            id: s.actor_id,
        },
        None => Caller {
            kind: "owner",
            id: owner,
        },
    };
    validate(request)?;
    if matches!(action, Action::Stop(_)) && request.expected_head_sha.is_some() {
        return Err(AppError::BadRequest(
            "expected_head_sha is only accepted for enqueue".into(),
        ));
    }
    let github = state
        .config
        .delivery
        .as_ref()
        .and_then(|d| d.github.as_ref());
    let app = GitHubApp::from_config(github)
        .map_err(|_| AppError::UpdatesUnavailable("the GitHub App is not configured".into()))?;
    let repository = repository(state, request.project_id).await?;
    intervene(state, (caller, action), request, (&app, &repository)).await
}

fn validate(request: &Request) -> Result<(), AppError> {
    let reason = request.reason.trim();
    if request.operation_id.is_nil()
        || request.project_id.is_nil()
        || !(1..=1_000_000_000).contains(&request.number)
        || reason.is_empty()
        || request.reason.chars().count() > REASON_CHARS
    {
        return Err(AppError::BadRequest(
            "a pull request intervention needs operation_id, project_id, number (1..1000000000) and a non-empty reason of at most 2048 characters".into(),
        ));
    }
    Ok(())
}

/// The forge repository the project's current binding delivers to.
async fn repository(
    state: &AppState,
    project: Uuid,
) -> Result<aq_delivery::GitHubRepository, AppError> {
    let binding = crate::project_bindings::current(state, project)
        .await?
        .binding;
    let git = aq_delivery::commands::GitTarget {
        repository_id: binding.repository_id,
        binding_generation: binding.repository_binding_generation,
    };
    aq_delivery::commands::onboarded_target(&state.store.pool, project, git)
        .await
        .map_err(db)?
        .map(|target| target.github)
        .ok_or_else(|| AppError::Conflict("the project has no onboarded GitHub repository".into()))
}

fn digest(action: Action<'_>, request: &Request) -> String {
    let mut canonical = json!({"action": action.as_str(), "project_id": request.project_id,
        "number": request.number, "reason": request.reason});
    if let Action::Enqueue(head) = action {
        canonical["expected_head_sha"] = json!(head);
    }
    hex::encode(Sha256::digest(canonical.to_string().as_bytes()))
}

/// Successful enqueue receipts live in the audit row. Its stable key allows
/// replay without a scan or a schema change.
fn enqueue_audit_id(operation: Uuid) -> Uuid {
    Uuid::new_v5(&operation, b"aq.pull_request.enqueue.audit.v1")
}

async fn intervene(
    state: &AppState,
    (caller, action): (Caller, Action<'_>),
    request: &Request,
    (forge, repository): (&dyn GitHubAdapter, &aq_delivery::GitHubRepository),
) -> Result<Json<Value>, AppError> {
    let digest = digest(action, request);
    let enqueue_audit_id = enqueue_audit_id(request.operation_id);
    let repo = format!("{}/{}", repository.owner, repository.name);
    let repeat_ms = if matches!(action, Action::Enqueue(_)) {
        aq_role_settings::delivery_limits(&state.store.pool)
            .await
            .map_or(0, |(limits, _)| limits.decision_repeat_ms)
    } else {
        0
    };
    let mut tx = state.store.pool.begin().await.map_err(db)?;
    // Retries of one operation wait for the first to finish, then replay it.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!(
            "pull-request-intervention:{}",
            request.operation_id
        ))
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    let mut receipt = interventions::recorded(&mut tx, request.operation_id)
        .await
        .map_err(db)?;
    if receipt.is_none() {
        receipt = sqlx::query_as(
            "SELECT target->>'request_digest', target-'request_digest' FROM command_audit
             WHERE audit_id=$1 AND command='pull_request.enqueue' AND decision='allow'",
        )
        .bind(enqueue_audit_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
    }
    if let Some((recorded, response)) = receipt {
        if recorded != digest {
            return Err(AppError::Conflict(
                "operation ID reused with changed content".into(),
            ));
        }
        return Ok(Json(response));
    }
    interventions::lock(&mut tx, request.project_id, request.number)
        .await
        .map_err(db)?;
    let now = (state.clock)().timestamp_millis().max(1);
    let target = |forge: Value| {
        let mut target = json!({"action": action.as_str(), "repository": repo, "number": request.number,
            "reason": request.reason, "forge": forge});
        if let Action::Enqueue(head) = action {
            target["expected_head_sha"] = json!(head);
        }
        target
    };
    let forge_answer = match action {
        Action::Stop(interventions::Action::Close) => forge.close(repository, request.number).await.map(|pr| {
            json!({"state": match pr.state {
                aq_delivery::PullRequestState::Merged => "merged",
                aq_delivery::PullRequestState::Open => "open",
                aq_delivery::PullRequestState::Closed => "closed",
            }, "url": (!pr.url.is_empty()).then_some(pr.url)})
        }),
        Action::Stop(interventions::Action::Dequeue) => forge
            .dequeue(repository, request.number)
            .await
            .map(|removed| json!({"state": if removed { "dequeued" } else { "not_queued" }})),
        Action::Enqueue(head) => forge
            .enqueue(repository, request.number, head)
            .await
            .map(|added| json!({"state": if added { "enqueued" } else { "already_queued" }, "head": head})),
    };
    let forge_answer = match forge_answer {
        Ok(answer) => answer,
        Err(error) => {
            drop(tx);
            let (code, refusal) = refusal(&error);
            let message = refusal.to_api_error().message;
            let mut target = target(json!({"error": error.code(), "message": message}));
            if let GitHubApiError::Status { status, .. } = error {
                target["forge"]["status"] = json!(status);
            }
            let audit = Audit {
                id: Uuid::new_v4(),
                caller,
                action,
                project: request.project_id,
                operation: request.operation_id,
                task: None,
            };
            audit.write(state, now, &target, Some(code)).await?;
            return Err(refusal);
        }
    };
    let backing = if let Action::Stop(stop) = action
        && (stop == interventions::Action::Dequeue || forge_answer["state"] == "closed")
    {
        interventions::settle(&mut tx, (request.project_id, request.number), stop, now)
            .await
            .map_err(db)?
    } else {
        // Enqueueing and closing an already merged PR do not settle waits.
        interventions::Backing {
            tasks: interventions::backing_tasks(&mut tx, request.project_id, request.number)
                .await
                .map_err(db)?,
            operations: vec![],
        }
    };
    // Only the fresh forge answer counts. Idempotent replays returned above.
    let entry = match action {
        Action::Enqueue(head) => Some((head, None)),
        Action::Stop(_) => None,
    };
    aq_delivery::commands::record_queue(
        &mut tx,
        request.project_id,
        request.number,
        entry,
        now,
        repeat_ms,
    )
    .await;
    let audit_id = match action {
        Action::Stop(_) => Uuid::new_v4(),
        Action::Enqueue(_) => enqueue_audit_id,
    };
    let mut response = json!({
        "operation_id": request.operation_id,
        "action": action.as_str(),
        "project_id": request.project_id,
        "repository": repo,
        "number": request.number,
        "reason": request.reason,
        "actor": caller.kind,
        "audit_id": audit_id,
        "forge": forge_answer,
        "settlement": backing.to_json(),
    });
    let target = match action {
        Action::Stop(stop) => {
            interventions::record(
                &mut tx,
                &Receipt {
                    operation_id: request.operation_id,
                    action: stop,
                    project_id: request.project_id,
                    repository: &repo,
                    number: request.number,
                    reason: &request.reason,
                    caller_kind: caller.kind,
                    caller_id: caller.id,
                    payload_digest: &digest,
                    tasks: &backing.tasks,
                    response: &response,
                    recorded_at_ms: now,
                },
            )
            .await
            .map_err(db)?;
            let mut target = target(response["forge"].clone());
            target["settlement"] = response["settlement"].clone();
            target
        }
        Action::Enqueue(head) => {
            response["expected_head_sha"] = json!(head);
            let mut target = response.clone();
            target["request_digest"] = json!(digest);
            target
        }
    };
    Audit {
        id: audit_id,
        caller,
        action,
        project: request.project_id,
        operation: request.operation_id,
        task: (backing.tasks.len() == 1).then(|| backing.tasks[0]),
    }
    .insert(&mut tx, now, &target, None)
    .await
    .map_err(db)?;
    tx.commit().await.map_err(db)?;
    Ok(Json(response))
}

/// The audit reason code and the caller's error for a forge refusal. The
/// text is GitHub's own message, scrubbed; no credential is ever in it.
fn refusal(error: &GitHubApiError) -> (&'static str, AppError) {
    let text = crate::platform_diagnostics::scrub(&error.to_string());
    let text: String = text.chars().take(512).collect();
    match error {
        GitHubApiError::AppPermissionMissing => (
            "app_permission_missing",
            AppError::PullRequestInterventionRefused("app_permission_missing", text),
        ),
        GitHubApiError::PullRequestDraft => (
            "pull_request_draft",
            AppError::PullRequestInterventionRefused("pull_request_draft", text),
        ),
        GitHubApiError::NotFound => (
            "pull_request_not_found",
            AppError::NotFound("the forge has no such pull request".into()),
        ),
        GitHubApiError::Transport(_)
        | GitHubApiError::Retryable { .. }
        | GitHubApiError::Protocol(_)
        | GitHubApiError::Status {
            status: 500..=599, ..
        } => (
            "forge_unavailable",
            AppError::UpdatesUnavailable(format!(
                "forge unavailable; retry the same operation: {text}"
            )),
        ),
        _ => (
            "forge_refused",
            AppError::Conflict(format!("the forge refused: {text}")),
        ),
    }
}

struct Audit<'a> {
    id: Uuid,
    caller: Caller,
    action: Action<'a>,
    project: Uuid,
    operation: Uuid,
    task: Option<Uuid>,
}
impl Audit<'_> {
    const INSERT: &'static str = "INSERT INTO command_audit(audit_id,recorded_at_ms,caller_kind,caller_id,task_id,project_id,command,grant_operation,target,decision,reason_code,operation_id,request_id) VALUES($1,$2,$3,$4,$5,$6,$7,'pull_request.admin',$8,$9,$10,$11,$1)";
    fn command(&self) -> &'static str {
        match self.action {
            Action::Stop(interventions::Action::Close) => "pull_request.close",
            Action::Stop(interventions::Action::Dequeue) => "pull_request.dequeue",
            Action::Enqueue(_) => "pull_request.enqueue",
        }
    }
    async fn insert(
        &self,
        db: &mut sqlx::PgConnection,
        now: i64,
        target: &Value,
        refused: Option<&str>,
    ) -> sqlx::Result<()> {
        sqlx::query(Self::INSERT)
            .bind(self.id)
            .bind(now)
            .bind(self.caller.kind)
            .bind(self.caller.id)
            .bind(self.task)
            .bind(self.project)
            .bind(self.command())
            .bind(target)
            .bind(if refused.is_some() { "deny" } else { "allow" })
            .bind(refused)
            .bind(self.operation)
            .execute(db)
            .await?;
        Ok(())
    }
    /// A refusal's row, outside the rolled-back receipt transaction.
    async fn write(
        &self,
        state: &AppState,
        now: i64,
        target: &Value,
        refused: Option<&str>,
    ) -> Result<(), AppError> {
        let mut conn = state.store.pool.acquire().await.map_err(db)?;
        self.insert(&mut conn, now, target, refused)
            .await
            .map_err(db)
    }
}
