//! Exact Home source approvals. Publication targets are copied unchanged.
//! A durable intent precedes aq-git I/O, so a lost response can be replayed
//! against the original generation without adopting another operation's update.
//! Each generation committed here is recorded in `repository_binding_ref_changes`
//! ([`aq_delivery::binding_refs`]): it changed only allowed_refs, so a result
//! admitted under an older generation can still publish and be recovered.
use super::*;
use aq_delivery::{
    OperationContext,
    repository_onboarding::{self as wire, Git},
};
use aq_supervisor_control::read::{DelegatedSupervisor, acting_supervisor};
use axum::{
    Extension,
    http::StatusCode,
    response::{IntoResponse, Response},
};

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Request {
    operation_id: Uuid,
    expected_revision: u64,
    branch: String,
}

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/projects/{id}/binding/refs", get(show))
        .route("/api/projects/{id}/binding/refs/add", post(add))
        .route("/api/projects/{id}/binding/refs/remove", post(remove))
}

async fn add(
    State(state): State<AppState>,
    RequireOwner(actor): RequireOwner,
    supervisor: Option<Extension<DelegatedSupervisor>>,
    Path(id): Path<Uuid>,
    Json(request): Json<Request>,
) -> Result<Response> {
    change(&state, actor.id, supervisor, id, request, true).await
}
async fn remove(
    State(state): State<AppState>,
    RequireOwner(actor): RequireOwner,
    supervisor: Option<Extension<DelegatedSupervisor>>,
    Path(id): Path<Uuid>,
    Json(request): Json<Request>,
) -> Result<Response> {
    change(&state, actor.id, supervisor, id, request, false).await
}
fn response(value: Value) -> Response {
    let status = if value["disposition"] == "refused" {
        StatusCode::CONFLICT
    } else {
        StatusCode::OK
    };
    (status, Json(value)).into_response()
}
fn refusal(code: &str) -> Response {
    (
        StatusCode::CONFLICT,
        Json(json!({"error":code,"refusal":{"code":code}})),
    )
        .into_response()
}
fn branch_ref(branch: &str) -> Option<String> {
    if branch.is_empty()
        || branch.len() > 255
        || branch == "HEAD"
        || branch.starts_with(['-', '/'])
        || branch.starts_with("refs/")
        || branch.starts_with("aq-try/")
        || branch.contains("..")
        || branch.split('/').any(|part| {
            part.is_empty()
                || part.starts_with('.')
                || part.ends_with('.')
                || part.ends_with(".lock")
                || !part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        })
    {
        return None;
    }
    Some(format!("refs/heads/{branch}"))
}

async fn call(
    state: &AppState,
    repository: Uuid,
    generation: u64,
    op: Uuid,
    operation: &str,
    params: Value,
) -> Result<Value> {
    let socket = state
        .source_retention
        .as_ref()
        .map(|rt| rt.config.git_socket.as_path());
    match wire::aq_git(
        socket,
        OperationContext {
            operation_id: op,
            repository_id: repository,
            binding_generation: generation,
        },
        operation,
        params,
    )
    .await
    {
        Git::Ok(value) => Ok(value),
        Git::Refused { code, message } => Err(conflict(&format!(
            "aq-git {code}: {message}; retry the same operation_id"
        ))),
        Git::Unavailable => Err(conflict("aq-git unavailable; retry the same operation_id")),
    }
}
async fn update(
    state: &AppState,
    repository: Uuid,
    operation: Uuid,
    binding: &Value,
    step: &str,
) -> Result<()> {
    let generation = binding["binding_generation"]
        .as_u64()
        .ok_or(AppError::Internal)?;
    let updated = call(
        state,
        repository,
        generation - 1,
        crate::repository_onboarding::step_operation(operation, step),
        "repo.binding-update",
        json!({"binding":binding,"reason":"AQ Home branch source approval"}),
    )
    .await?;
    for key in [
        "repository_id",
        "binding_generation",
        "allowed_refs",
        "allowed_targets",
    ] {
        if updated[key] != binding[key] {
            return Err(conflict("aq-git returned another binding"));
        }
    }
    Ok(())
}

async fn change(
    state: &AppState,
    actor: Uuid,
    supervisor: Option<Extension<DelegatedSupervisor>>,
    id: Uuid,
    request: Request,
    add: bool,
) -> Result<Response> {
    let supervisor = supervisor.map(|Extension(s)| s).or_else(acting_supervisor);
    if supervisor.is_some_and(|s| s.project_id.is_some()) {
        return Err(AppError::Forbidden(
            "a project supervisor cannot approve Home refs".into(),
        ));
    }
    if id.is_nil()
        || request.operation_id.is_nil()
        || request.expected_revision == 0
        || request.expected_revision >= i64::MAX as u64
    {
        return Err(bad("invalid refs mutation identity/revision"));
    }
    let Some(target) = branch_ref(&request.branch) else {
        return Ok(refusal("invalid_branch"));
    };
    let digest = aq_profiles::digest(
        &json!({"kind":"binding.refs","project_id":id,"add":add,"request":request}),
    )
    .map_err(|_| AppError::Internal)?;
    // Lock before I/O; offers fence on the binding row. An intent is committed
    // separately while these locks remain held, before any external mutation.
    let mut tx = crate::profiled_execution::policies::begin_install(state).await?;
    lock_binding(&mut tx).await?;
    let saved = existing_receipt(&mut *tx, actor, request.operation_id, &digest).await?;
    if let Some(saved) = &saved
        && saved["disposition"] != "preparing"
    {
        return Ok(response(saved.clone()));
    }
    let row = sqlx::query(&format!("SELECT revision,binding,validated_at_ms,binding_observation,NOT ({}) AS deleted FROM project_execution_bindings b WHERE project_id=$1 FOR UPDATE", delete::NOT_DELETED))
        .bind(id).fetch_optional(&mut *tx).await.map_err(db)?
        .ok_or_else(|| AppError::NotFound("project not found".into()))?;
    if row.get::<bool, _>("deleted") {
        return Err(conflict(delete::DELETED));
    }
    let mut current = record(row)?;
    if current.revision != request.expected_revision {
        return Ok(refusal("revision_conflict"));
    }
    if !add
        && (target == "refs/heads/main"
            || current
                .binding
                .publication
                .as_ref()
                .is_some_and(|p| p.target == target))
    {
        return Ok(refusal("protected_branch"));
    }
    let repository = current.binding.repository_id;
    let generation = current.binding.repository_binding_generation;
    let mut intent = if let Some(saved) = saved {
        saved
    } else {
        let original = call(
            state,
            repository,
            generation,
            Uuid::new_v4(),
            "repo.show",
            json!({}),
        )
        .await?;
        if original["repository_id"] != json!(repository)
            || original["binding_generation"] != generation
        {
            return Err(conflict("aq-git returned another repository binding"));
        }
        let mut desired = original.clone();
        let refs = desired["allowed_refs"]
            .as_array_mut()
            .ok_or_else(|| conflict("missing allowed_refs"))?;
        let present = refs.iter().any(|r| r == &target);
        if add && !present {
            refs.push(json!(target));
        }
        if !add {
            refs.retain(|r| r != &target);
        }
        let changed = present != add;
        desired["binding_generation"] = json!(generation + u64::from(changed));
        let operations: i64 =
            sqlx::query_scalar("SELECT count(*) FROM project_execution_operations")
                .fetch_one(&mut *tx)
                .await
                .map_err(db)?;
        if operations >= 100_000 {
            return Err(conflict("project policy retention quota reached"));
        }
        let intent = json!({"disposition":"preparing","original":original,"desired":desired,"changed":changed});
        sqlx::query("INSERT INTO project_execution_operations(actor_id,operation_id,payload_digest,response) VALUES($1,$2,$3,$4)")
            .bind(actor).bind(request.operation_id).bind(&digest).bind(&intent).execute(&state.store.pool).await.map_err(db)?;
        intent
    };
    let changed = intent["changed"] == true;
    if changed {
        update(
            state,
            repository,
            request.operation_id,
            &intent["desired"],
            "refs.update",
        )
        .await?;
    }
    let desired_generation = intent["desired"]["binding_generation"]
        .as_u64()
        .ok_or(AppError::Internal)?;
    if add && intent.get("missing").is_none() {
        let observed = call(
            state,
            repository,
            desired_generation,
            Uuid::new_v4(),
            "repo.sync",
            json!({"refs":[target]}),
        )
        .await?;
        if observed["availability"] != "available" {
            return Err(conflict("remote unavailable; retry the same operation_id"));
        }
        let exists = observed["refs"][&target]
            .as_str()
            .is_some_and(|s| s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit()));
        intent["missing"] = json!(!exists);
        // Persist the observation before restoring a missing branch's approval.
        sqlx::query("UPDATE project_execution_operations SET response=$3 WHERE actor_id=$1 AND operation_id=$2")
            .bind(actor).bind(request.operation_id).bind(&intent).execute(&state.store.pool).await.map_err(db)?;
    }
    let missing = intent["missing"] == true;
    let mut final_binding = intent["desired"].clone();
    if missing && changed {
        final_binding = intent["original"].clone();
        final_binding["binding_generation"] = json!(desired_generation + 1);
        update(
            state,
            repository,
            request.operation_id,
            &final_binding,
            "refs.restore",
        )
        .await?;
    }
    let final_generation = final_binding["binding_generation"]
        .as_u64()
        .ok_or(AppError::Internal)?;
    // Replace the durable intent with the revisioned final receipt atomically.
    sqlx::query("DELETE FROM project_execution_operations WHERE actor_id=$1 AND operation_id=$2")
        .bind(actor)
        .bind(request.operation_id)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    let mut revision = current.revision;
    if final_generation != generation {
        current.binding.repository_binding_generation = final_generation;
        let observation = prepare_binding(state, &mut tx, &current.binding).await?;
        let mutated = mutate_locked(
            state,
            &mut tx,
            actor,
            id,
            request.operation_id,
            request.expected_revision,
            &digest,
            Some((current.binding, observation)),
            false,
        )
        .await?;
        revision = mutated["record"]["revision"]
            .as_u64()
            .ok_or(AppError::Internal)?;
        sqlx::query("UPDATE repository_onboardings SET state=state || jsonb_build_object('binding_generation',$3::bigint),updated_at_ms=$4 WHERE project_id=$1 AND repository_id=$2 AND step='bound'")
            .bind(id).bind(repository).bind(final_generation as i64).bind((state.clock)().timestamp_millis().max(1))
            .execute(&mut *tx).await.map_err(db)?;
        // Every generation this operation committed only changed allowed_refs,
        // so results admitted before it keep their publication target.
        sqlx::query("INSERT INTO repository_binding_ref_changes(repository_id,generation,project_id,operation_id,recorded_at_ms) SELECT $1,g,$2,$3,$4 FROM generate_series($5::bigint+1,$6::bigint) g")
            .bind(repository).bind(id).bind(request.operation_id).bind((state.clock)().timestamp_millis().max(1))
            .bind(generation as i64).bind(final_generation as i64)
            .execute(&mut *tx).await.map_err(db)?;
    }
    let receipt = json!({"operation_id":request.operation_id,"project_id":id,"revision":revision,
        "repository_binding_generation":final_generation,"allowed_refs":final_binding["allowed_refs"],
        "allowed_targets":final_binding["allowed_targets"],
        "disposition":if missing {"refused"} else if changed {"changed"} else {"unchanged"},
        "refusal":if missing {json!({"code":"branch_not_found"})} else {Value::Null}});
    sqlx::query("INSERT INTO project_execution_operations(actor_id,operation_id,payload_digest,response) VALUES($1,$2,$3,$4) ON CONFLICT(actor_id,operation_id) DO UPDATE SET response=excluded.response")
        .bind(actor).bind(request.operation_id).bind(&digest).bind(&receipt).execute(&mut *tx).await.map_err(db)?;
    sqlx::query("INSERT INTO command_audit(audit_id,recorded_at_ms,caller_kind,caller_id,project_id,command,grant_operation,target,decision,reason_code,operation_id,request_id) VALUES($1,$2,$3,$4,$5,$6,'project.admin',$7,$8,$9,$10,$1)")
        .bind(Uuid::new_v4()).bind((state.clock)().timestamp_millis().max(1))
        .bind(if supervisor.is_some() {"supervisor"} else {"owner"})
        .bind(supervisor.map_or(actor, |s| s.actor_id)).bind(id)
        .bind(if add {"project.binding.refs.add"} else {"project.binding.refs.remove"})
        .bind(json!({"project_id":id,"ref":target})).bind(if missing {"deny"} else {"allow"})
        .bind(if missing {Some("branch_not_found")} else {None}).bind(request.operation_id)
        .execute(&mut *tx).await.map_err(db)?;
    tx.commit().await.map_err(db)?;
    install_profiled_policies_after_commit(state).await;
    Ok(response(receipt))
}

async fn show(
    State(state): State<AppState>,
    RequireOwner(_): RequireOwner,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>> {
    let current = current(&state, id).await?;
    Ok(Json(
        call(
            &state,
            current.binding.repository_id,
            current.binding.repository_binding_generation,
            Uuid::new_v4(),
            "repo.show",
            json!({}),
        )
        .await?,
    ))
}
