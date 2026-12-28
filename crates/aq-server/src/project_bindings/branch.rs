//! Owner branch change (`project.branch.change`): moves an onboarded project to
//! another branch of the same repository. The project keeps its ID, task
//! history, knowledge, supervisor conversation and results; new tasks start
//! from and publish to the new branch.
//!
//! The branch is held in four places that must agree or delivery silently
//! stops: the aq-git binding (`allowed_refs`, `allowed_targets`, generation),
//! the project binding (`publication.target`, `repository_binding_generation`),
//! the execution entry (`source` named ref) and the onboarding row
//! (`default_branch`, `binding_generation`).
//!
//! 1. The project must be paused (dispatch stays held for the whole operation)
//!    and quiet: no live attempt and no result waiting for a delivery decision.
//!    A refusal names each blocker (`project_branch_change_blocked`).
//! 2. aq-git `repo.binding-update` adds `refs/heads/<branch>` to the allowed
//!    refs and targets at generation + 1. A binding already at that generation
//!    with the new ref counts as done, so a retry resumes here.
//! 3. The branch must exist on the remote (`repo.sync` of the new ref).
//! 4. One transaction, under the profiled-policy install lock and the project
//!    binding write lock, re-checks quiescence and writes the project binding
//!    (a new revision with history), the execution entry and the onboarding
//!    row, the receipt and an audit row. Policies are installed after commit.
//!
//! The generation always advances, so work frozen on the old generation can
//! never deliver to the new branch: its fences refuse it.
//!
//! A branch that does not exist is refused, but only after step 2 (aq-git can
//! observe only refs its binding allows). The refusal then commits the new
//! generation with the old branch, so the four places still agree; the extra
//! allowed ref in aq-git is harmless. If the owner abandons an operation after
//! step 2, retrying the same `operation_id` finishes it: until then the project
//! binding is one generation behind aq-git and nothing new can start.
use super::*;
use crate::profiled_execution::{config::effective, policies};
use aq_delivery::{
    OperationContext,
    project_execution::{self as stored, deletion},
    repository_onboarding::{self as wire, Git},
};
use aq_supervisor_control::read::{DelegatedSupervisor, acting_supervisor};
use axum::{
    Extension,
    http::StatusCode,
    response::{IntoResponse, Response},
};

/// The typed refusal code of a branch change with blockers.
const BLOCKED: &str = "project_branch_change_blocked";
/// The blocker of a project that still admits new attempts.
const NOT_PAUSED: &str = "project_not_paused";
/// The blockers of [`deletion::blockers`] that also block a branch change.
const QUIET: [&str; 2] = ["live_attempts", "pending_deliveries"];
/// The refusal code of a branch the remote does not have.
const BRANCH_NOT_FOUND: &str = "branch_not_found";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct BranchRequest {
    operation_id: Uuid,
    expected_revision: u64,
    /// A branch name such as `main` or `release/v1.4.0`, without `refs/heads/`.
    branch: String,
}

pub(super) fn routes() -> Router<AppState> {
    Router::new().route("/api/projects/{id}/branch", post(change))
}

async fn change(
    State(state): State<AppState>,
    RequireOwner(actor): RequireOwner,
    supervisor: Option<Extension<DelegatedSupervisor>>,
    Path(id): Path<Uuid>,
    Json(request): Json<BranchRequest>,
) -> Result<Response> {
    if supervisor.is_some() || acting_supervisor().is_some() {
        return Err(AppError::Forbidden(
            "only the owner can change a project's branch".into(),
        ));
    }
    if id.is_nil()
        || request.operation_id.is_nil()
        || request.expected_revision == 0
        || request.expected_revision >= i64::MAX as u64
    {
        return Err(bad("invalid branch change identity/revision"));
    }
    let target = target_ref(&request.branch)?;
    let digest = aq_profiles::digest(&json!({"kind":"branch","project_id":id,"request":request}))
        .map_err(|_| bad("invalid project mutation"))?;
    let receipt =
        match existing_receipt(&state.store.pool, actor.id, request.operation_id, &digest).await? {
            Some(receipt) => receipt,
            None => {
                let change = Change {
                    actor: actor.id,
                    project: id,
                    operation: request.operation_id,
                    expected: request.expected_revision,
                    branch: &request.branch,
                    target: &target,
                    digest: &digest,
                };
                match change.run(&state).await? {
                    Ok(receipt) => receipt,
                    Err(blockers) => return Ok(blocked(id, blockers)),
                }
            }
        };
    install_profiled_policies_after_commit(&state).await;
    let status = if receipt["disposition"] == "refused" {
        StatusCode::CONFLICT
    } else {
        StatusCode::OK
    };
    Ok((status, Json(receipt)).into_response())
}

/// `refs/heads/<branch>` for a plain branch name. A full ref, a name under
/// AQ's own task branches (`aq/`) and anything Git would not accept as a
/// branch are refused.
fn target_ref(branch: &str) -> Result<String> {
    let invalid = || {
        bad(
            "invalid branch name: give a branch such as main or release/v1.4.0, without refs/heads/",
        )
    };
    if branch.is_empty()
        || branch.len() > 255
        || branch != branch.trim()
        || branch.starts_with("refs/")
        || branch.starts_with("aq/")
        || branch.starts_with('-')
        || branch.ends_with('/')
        || branch == "HEAD"
    {
        return Err(invalid());
    }
    let target = format!("refs/heads/{branch}");
    crate::delivery::PublicationPolicy {
        mode: crate::delivery::PublicationMode::FastForward,
        target: target.clone(),
        wait_for_checks: None,
    }
    .validate()
    .map_err(|_| invalid())?;
    aq_admission::SourceSelection::NamedRef {
        reference: aq_admission::Label::new(target.clone()).map_err(|_| invalid())?,
    }
    .validate()
    .map_err(|_| invalid())?;
    Ok(target)
}

fn blocked(id: Uuid, blockers: Vec<Value>) -> Response {
    let codes: Vec<&str> = blockers.iter().filter_map(|b| b["code"].as_str()).collect();
    let body = json!({
        "error": BLOCKED,
        "message": format!(
            "the project's branch cannot change yet: {}. Pause the project and let its running work and deliveries finish, then retry.",
            codes.join(", ")
        ),
        "project_id": id,
        "blockers": blockers,
    });
    (StatusCode::CONFLICT, Json(body)).into_response()
}

/// What keeps project `id` from changing its branch now, in a fixed order.
async fn blockers(tx: &mut sqlx::Transaction<'_, sqlx::Postgres>, id: Uuid) -> Result<Vec<Value>> {
    // Read through the row's JSON: a store older than the pause column has
    // no paused project.
    let paused: Option<Value> = sqlx::query_scalar(
        "SELECT to_jsonb(b)->'paused' FROM project_execution_bindings b WHERE project_id=$1",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)?
    .flatten();
    let mut out = Vec::new();
    if paused.is_none_or(|p| p.is_null()) {
        out.push(json!({"code":NOT_PAUSED,"count":1,"ids":[]}));
    }
    for blocker in deletion::blockers(tx, id, false).await.map_err(db)? {
        if QUIET.contains(&blocker.code) {
            out.push(serde_json::to_value(&blocker).map_err(|_| AppError::Internal)?);
        }
    }
    Ok(out)
}

struct Change<'a> {
    actor: Uuid,
    project: Uuid,
    operation: Uuid,
    expected: u64,
    branch: &'a str,
    target: &'a str,
    digest: &'a str,
}

/// The current binding and its bound onboarding rows.
struct Current {
    record: ProjectRecord,
    /// `refs/heads/...` the project publishes to now.
    target: String,
    /// Whether every onboarding row already names the target and generation.
    onboarding_agrees: bool,
}

impl Change<'_> {
    async fn run(&self, state: &AppState) -> Result<std::result::Result<Value, Vec<Value>>> {
        let current = self.load(state).await?;
        let generation = current.record.binding.repository_binding_generation;
        if current.target == self.target && current.onboarding_agrees {
            return self.unchanged(state).await.map(Ok);
        }
        let mut tx = state.store.pool.begin().await.map_err(db)?;
        let found = blockers(&mut tx, self.project).await?;
        tx.rollback().await.map_err(db)?;
        if !found.is_empty() {
            return Ok(Err(found));
        }
        let repository = current.record.binding.repository_id;
        let git = BindingUpdate {
            state,
            change: self,
            repository,
        };
        let next = git.ensure(generation).await?;
        let exists = git.branch_exists(next).await?;
        self.commit(state, current, next, exists).await
    }

    async fn load(&self, state: &AppState) -> Result<Current> {
        let row = sqlx::query(&format!(
            "SELECT revision,binding,validated_at_ms,binding_observation,NOT ({}) AS deleted
             FROM project_execution_bindings b WHERE project_id=$1",
            delete::NOT_DELETED
        ))
        .bind(self.project)
        .fetch_optional(&state.store.pool)
        .await
        .map_err(db)?
        .ok_or_else(|| AppError::NotFound("project not found".into()))?;
        if row.get::<bool, _>("deleted") {
            return Err(conflict(delete::DELETED));
        }
        let record = record(row)?;
        if record.revision != self.expected {
            return Err(conflict("project revision changed"));
        }
        let target = record
            .binding
            .publication
            .as_ref()
            .map(|p| p.target.clone())
            .ok_or_else(|| conflict("project has no publication policy"))?;
        let rows: Vec<Value> = sqlx::query_scalar(
            "SELECT state FROM repository_onboardings
             WHERE project_id=$1 AND repository_id=$2 AND step='bound'",
        )
        .bind(self.project)
        .bind(record.binding.repository_id)
        .fetch_all(&state.store.pool)
        .await
        .map_err(db)?;
        if rows.is_empty() {
            return Err(conflict(
                "project has no bound repository onboarding; only an onboarded project can change its branch",
            ));
        }
        let generation = record.binding.repository_binding_generation;
        let onboarding_agrees = rows.iter().all(|s| {
            s["default_branch"].as_str() == Some(self.branch)
                && s["binding_generation"].as_u64() == Some(generation)
        });
        Ok(Current {
            record,
            target,
            onboarding_agrees,
        })
    }

    /// The project already publishes to the branch: a receipt, no change.
    async fn unchanged(&self, state: &AppState) -> Result<Value> {
        let mut tx = state.store.pool.begin().await.map_err(db)?;
        lock_binding(&mut tx).await?;
        if let Some(receipt) =
            existing_receipt(&mut *tx, self.actor, self.operation, self.digest).await?
        {
            return Ok(receipt);
        }
        let row: Option<(i64, Value)> =
            sqlx::query_as("SELECT revision,binding FROM project_execution_bindings WHERE project_id=$1 FOR UPDATE")
                .bind(self.project)
                .fetch_optional(&mut *tx)
                .await
                .map_err(db)?;
        let (revision, binding) =
            row.ok_or_else(|| AppError::NotFound("project not found".into()))?;
        if revision as u64 != self.expected {
            return Err(conflict("project revision changed"));
        }
        let response = json!({
            "operation_id": self.operation,
            "project_id": self.project,
            "disposition": "unchanged",
            "revision": revision,
            "branch": self.branch,
            "target": self.target,
            "repository_binding_generation": binding["repository_binding_generation"],
        });
        insert_receipt(&mut tx, self, &response).await?;
        tx.commit().await.map_err(db)?;
        Ok(response)
    }

    async fn commit(
        &self,
        state: &AppState,
        current: Current,
        generation: u64,
        exists: bool,
    ) -> Result<std::result::Result<Value, Vec<Value>>> {
        let previous = current.record.binding.repository_binding_generation;
        let mut binding = current.record.binding.clone();
        binding.repository_binding_generation = generation;
        let target = if exists {
            self.target
        } else {
            current.target.as_str()
        };
        if let Some(publication) = binding.publication.as_mut() {
            publication.target = target.to_owned();
        }
        let branch = target
            .strip_prefix("refs/heads/")
            .ok_or(AppError::Internal)?;
        let observation = {
            let mut conn = state.store.pool.acquire().await.map_err(db)?;
            prepare_binding(state, &mut conn, &binding).await?
        };
        // The install lock first, as `project_execution::save` takes it, then
        // the binding write lock that project PUT takes.
        let mut tx = policies::begin_install(state).await?;
        lock_binding(&mut tx).await?;
        if let Some(receipt) =
            existing_receipt(&mut *tx, self.actor, self.operation, self.digest).await?
        {
            return Ok(Ok(receipt));
        }
        // An offer fences on this row shared; holding it exclusively orders
        // every concurrent offer before this re-check or after the commit.
        sqlx::query(
            "SELECT project_id FROM project_execution_bindings WHERE project_id=$1 FOR UPDATE",
        )
        .bind(self.project)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        let found = blockers(&mut tx, self.project).await?;
        if !found.is_empty() {
            return Ok(Err(found));
        }
        let mutated = mutate_locked(
            state,
            &mut tx,
            self.actor,
            self.project,
            self.operation,
            self.expected,
            self.digest,
            Some((binding, observation)),
            false,
        )
        .await?;
        let revision = mutated["record"]["revision"].clone();
        let source_updated = if exists {
            self.update_entry(state, &mut tx).await?
        } else {
            false
        };
        let now = (state.clock)().timestamp_millis().max(1);
        let realigned = sqlx::query(
            "UPDATE repository_onboardings SET updated_at_ms=$6,
               state = state || jsonb_build_object('default_branch',$3::text,'binding_generation',$4::bigint)
                 || CASE WHEN state ? 'default_ref' THEN jsonb_build_object('default_ref',$5::text) ELSE '{}'::jsonb END
             WHERE project_id=$1 AND repository_id=$2 AND step='bound'",
        )
        .bind(self.project)
        .bind(current.record.binding.repository_id)
        .bind(branch)
        .bind(generation as i64)
        .bind(target)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        if realigned.rows_affected() == 0 {
            return Err(conflict("project repository onboarding changed"));
        }
        let mut response = json!({
            "operation_id": self.operation,
            "project_id": self.project,
            "revision": revision,
            "branch": branch,
            "target": target,
            "previous_target": current.target,
            "repository_binding_generation": generation,
            "previous_generation": previous,
        });
        if exists {
            response["disposition"] = json!("changed");
            response["execution_source_updated"] = json!(source_updated);
        } else {
            response["disposition"] = json!("refused");
            response["refusal"] = json!({
                "code": BRANCH_NOT_FOUND,
                "requested_branch": self.branch,
                "message": format!("{} does not exist in the repository; the project keeps publishing to {target}. Push the branch first, then use a new operation_id.", self.target),
            });
        }
        sqlx::query(
            "UPDATE project_execution_operations SET response=$3 WHERE actor_id=$1 AND operation_id=$2",
        )
        .bind(self.actor)
        .bind(self.operation)
        .bind(&response)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        self.audit(&mut tx, now, &response).await?;
        tx.commit().await.map_err(db)?;
        tracing::info!(
            project = %self.project,
            actor = %self.actor,
            from = %current.target,
            to = %target,
            generation,
            "project branch changed"
        );
        Ok(Ok(response))
    }

    /// Points the execution entry's named ref at the new branch. A vault-only
    /// policy becomes a stored entry; a pinned immutable source is left alone.
    async fn update_entry(
        &self,
        state: &AppState,
        tx: &mut sqlx::Transaction<'static, sqlx::Postgres>,
    ) -> Result<bool> {
        let Some(config) = state.config.profiled_execution.as_deref() else {
            return Ok(false);
        };
        if !effective::tables(state) {
            return Ok(false);
        }
        let Some(mut policy) = effective::project(state, &mut **tx, self.project)
            .await
            .map_err(db)?
        else {
            return Ok(false);
        };
        if !matches!(
            policy.source,
            aq_admission::SourceSelection::NamedRef { .. }
        ) {
            return Ok(false);
        }
        policy.source = aq_admission::SourceSelection::NamedRef {
            reference: aq_admission::Label::new(self.target).map_err(|_| AppError::Internal)?,
        };
        policy.validate().map_err(AppError::BadRequest)?;
        policies::fence_configuration_locked(tx, config).await?;
        stored::save(tx, self.project, &policy).await.map_err(db)?;
        Ok(true)
    }

    /// One audit row, so dashboards and supervisors see who moved the branch.
    async fn audit(
        &self,
        tx: &mut sqlx::Transaction<'static, sqlx::Postgres>,
        now: i64,
        response: &Value,
    ) -> Result<()> {
        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO command_audit(audit_id,recorded_at_ms,caller_kind,caller_id,project_id,command,grant_operation,target,decision,reason_code,operation_id,request_id)
             VALUES($1,$2,'owner',$3,$4,'project.branch.change','project.admin',$5,$6,$7,$8,$1)",
        )
        .bind(id)
        .bind(now)
        .bind(self.actor)
        .bind(self.project)
        .bind(json!({
            "project_id": self.project,
            "requested_branch": self.branch,
            "previous_target": response["previous_target"],
            "target": response["target"],
            "repository_binding_generation": response["repository_binding_generation"],
            "revision": response["revision"],
        }))
        .bind(if response["disposition"] == "refused" {
            "deny"
        } else {
            "allow"
        })
        .bind(response["refusal"]["code"].as_str())
        .bind(self.operation)
        .execute(&mut **tx)
        .await
        .map_err(db)?;
        Ok(())
    }
}

async fn insert_receipt(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    change: &Change<'_>,
    response: &Value,
) -> Result<()> {
    let operations: i64 = sqlx::query_scalar("SELECT count(*) FROM project_execution_operations")
        .fetch_one(&mut **tx)
        .await
        .map_err(db)?;
    if operations >= 100_000 {
        return Err(conflict("project policy retention quota reached"));
    }
    sqlx::query("INSERT INTO project_execution_operations(actor_id,operation_id,payload_digest,response) VALUES($1,$2,$3,$4)")
        .bind(change.actor)
        .bind(change.operation)
        .bind(change.digest)
        .bind(response)
        .execute(&mut **tx)
        .await
        .map_err(db)?;
    Ok(())
}

/// Step 2 against aq-git, retry-safe.
struct BindingUpdate<'a> {
    state: &'a AppState,
    change: &'a Change<'a>,
    repository: Uuid,
}

impl BindingUpdate<'_> {
    async fn call(&self, operation: &str, generation: u64, params: Value, id: Uuid) -> Git {
        let socket = self
            .state
            .source_retention
            .as_ref()
            .map(|rt| rt.config.git_socket.as_path());
        wire::aq_git(
            socket,
            OperationContext {
                operation_id: id,
                repository_id: self.repository,
                binding_generation: generation,
            },
            operation,
            params,
        )
        .await
    }

    async fn show(&self, generation: u64) -> Git {
        self.call("repo.show", generation, json!({}), Uuid::new_v4())
            .await
    }

    fn allows(&self, binding: &Value) -> bool {
        let has = |key: &str| {
            binding[key]
                .as_array()
                .is_some_and(|refs| refs.iter().any(|r| r == self.change.target))
        };
        has("allowed_refs") && has("allowed_targets")
    }

    /// The aq-git generation that allows the new ref, advancing it once from
    /// `current` (the project binding's generation). A binding one generation
    /// ahead that already allows the ref is an earlier try's update.
    async fn ensure(&self, current: u64) -> Result<u64> {
        let (from, shown) = match self.show(current).await {
            Git::Ok(shown) => (current, shown),
            Git::Refused { code, .. } if code == "binding_conflict" => {
                match self.show(current + 1).await {
                    Git::Ok(shown) => (current + 1, shown),
                    Git::Refused { code, .. } => {
                        return Err(conflict(&format!(
                            "aq-git repository binding is not at generation {current} or {} ({code}); the project binding has drifted from aq-git",
                            current + 1
                        )));
                    }
                    Git::Unavailable => return Err(git_unavailable()),
                }
            }
            Git::Refused { code, message } => {
                return Err(conflict(&format!(
                    "aq-git refused the repository binding read ({code}): {message}"
                )));
            }
            Git::Unavailable => return Err(git_unavailable()),
        };
        if shown["binding_generation"].as_u64() != Some(from)
            || shown["repository_id"] != json!(self.repository)
        {
            return Err(conflict("aq-git answered for another repository binding"));
        }
        if from > current && self.allows(&shown) {
            return Ok(from);
        }
        let mut binding = shown;
        for key in ["allowed_refs", "allowed_targets"] {
            let refs = binding[key]
                .as_array_mut()
                .ok_or_else(|| conflict("aq-git repository binding has no allowed refs"))?;
            if !refs.iter().any(|r| r == self.change.target) {
                refs.push(json!(self.change.target));
            }
        }
        binding["binding_generation"] = json!(from + 1);
        let operation = crate::repository_onboarding::step_operation(
            self.change.operation,
            &format!("project.branch.binding-update.{from}"),
        );
        let reason = format!(
            "AQ project {} publishes to {}",
            self.change.project, self.change.target
        );
        match self
            .call(
                "repo.binding-update",
                from,
                json!({"binding":binding,"reason":reason}),
                operation,
            )
            .await
        {
            Git::Ok(updated)
                if updated["binding_generation"].as_u64() == Some(from + 1)
                    && self.allows(&updated) =>
            {
                Ok(from + 1)
            }
            Git::Ok(_) => Err(conflict(
                "aq-git answered the binding update with another binding",
            )),
            Git::Refused { code, message } => Err(conflict(&format!(
                "aq-git refused the repository binding update ({code}): {message}"
            ))),
            Git::Unavailable => Err(git_unavailable()),
        }
    }

    /// Whether the remote has the new branch, read at the new generation.
    async fn branch_exists(&self, generation: u64) -> Result<bool> {
        let target = self.change.target;
        match self
            .call(
                "repo.sync",
                generation,
                json!({"refs":[target]}),
                Uuid::new_v4(),
            )
            .await
        {
            Git::Ok(observed) if observed["availability"] == "available" => Ok(observed["refs"]
                [target]
                .as_str()
                .is_some_and(|oid| oid.len() == 40 && oid.bytes().all(|b| b.is_ascii_hexdigit()))),
            Git::Ok(_) => Err(conflict(
                "aq-git could not reach the remote to observe the branch; retry this operation",
            )),
            Git::Refused { code, message } => Err(conflict(&format!(
                "aq-git could not observe the branch ({code}): {message}; retry this operation"
            ))),
            Git::Unavailable => Err(git_unavailable()),
        }
    }
}

fn git_unavailable() -> AppError {
    conflict("aq-git is unavailable; retry this operation with the same operation_id")
}

#[cfg(test)]
mod tests {
    use super::target_ref;

    #[test]
    fn branch_names_are_plain_git_branches() {
        for ok in ["main", "release/v1.4.0", "feature_x", "v1.0"] {
            assert_eq!(target_ref(ok).unwrap(), format!("refs/heads/{ok}"));
        }
        for refused in [
            "",
            "refs/heads/main",
            "aq/task",
            "a..b",
            "main/",
            "-x",
            "HEAD",
            "with space",
            " main",
            "x.lock",
            "a@{b",
            "x~1",
            ".hidden",
        ] {
            assert!(target_ref(refused).is_err(), "{refused}");
        }
    }
}
