//! Owner admission of the reviewed PostgreSQL 17 capability-only revision.
use super::*;
use aq_environments::hosted::DESKTOP_PG_ENVIRONMENT;
use aq_supervisor_control::read::{DelegatedSupervisor, ReadOwner, acting_supervisor};
use axum::Extension;

const NAME: &str = "postgres17-canary";
const SOURCE: &str = "postgres17-canary@3";
const VERSION: &str = "4";
// Same reviewed prebuilt template as migration 0296.
const TEMPLATE: &str = "sha256:c98986ae16192f8e74589c8e65b45542dc99c028cb5c0d346ab83377ac1d6629";

/// The caller holds the binding write lock and the current project row.
pub(super) async fn check_binding_change(
    tx: &mut sqlx::PgConnection,
    projects: &ProjectConfig,
    old: Option<&Value>,
    new: &ProjectBinding,
) -> Result<()> {
    let allowed = |value: &Value| value.as_str() == Some(DESKTOP_PG_ENVIRONMENT);
    let had = old
        .and_then(|b| b["allowed_environments"].as_array())
        .is_some_and(|envs| envs.iter().any(allowed));
    let has = new
        .allowed_environments
        .iter()
        .any(|e| e == DESKTOP_PG_ENVIRONMENT);
    if has && !had {
        let node: Option<Uuid> = sqlx::query_scalar(
            "SELECT (to_jsonb(v)#>>'{desktop_pg_repair,node_id}')::uuid
             FROM environment_versions v WHERE environment_id=$1 AND version=$2 AND project_id=$3",
        )
        .bind(NAME)
        .bind(VERSION)
        .bind(new.project_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?
        .flatten();
        if node.is_none_or(|node| !new.eligible_node(projects, node)) {
            return Err(conflict(
                "desktop-pg environment requires the repaired project and approved node",
            ));
        }
    }
    if had != has {
        let active: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT FROM profiled_launches l JOIN execution_attempts a USING(attempt_id)
             LEFT JOIN profiled_authority_hot hot USING(attempt_id)
             WHERE l.launch_manifest#>>'{bindings,project_id}'=$1 AND a.holds_task
               AND COALESCE(hot.state,a.state)->>'status' IN ('offered','preparing','granted','cancelling','unknown'))",
        ).bind(new.project_id.to_string()).fetch_one(tx).await.map_err(db)?;
        if active {
            return Err(conflict(
                "wait for current project offers and attempts before changing desktop-pg approval",
            ));
        }
    }
    Ok(())
}

pub(super) fn routes() -> Router<AppState> {
    Router::new().route("/api/projects/{id}/environments/desktop-pg", post(admit))
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Admission {
    operation_id: Uuid,
    expected_revision: u64,
    node_id: Uuid,
    boot_id: Uuid,
}

async fn admit(
    State(state): State<AppState>,
    RequireOwner(actor): RequireOwner,
    supervisor: Option<Extension<DelegatedSupervisor>>,
    delegated_owner: Option<Extension<ReadOwner>>,
    Path(project): Path<Uuid>,
    Json(request): Json<Admission>,
) -> Result<Json<Value>> {
    #[cfg(feature = "supervisor_full_access")]
    let bridged_owner = aq_supervisor_control::owner::DELEGATED_OWNER
        .try_with(|_| ())
        .is_ok();
    #[cfg(not(feature = "supervisor_full_access"))]
    let bridged_owner = false;
    if supervisor.is_some()
        || acting_supervisor().is_some()
        || delegated_owner.is_some()
        || bridged_owner
    {
        return Err(AppError::Forbidden(
            "desktop-pg admission requires a human owner".into(),
        ));
    }
    if [
        project,
        request.node_id,
        request.boot_id,
        request.operation_id,
    ]
    .iter()
    .any(Uuid::is_nil)
        || !(1..i64::MAX as u64).contains(&request.expected_revision)
    {
        return Err(bad("invalid desktop-pg admission identity/revision"));
    }
    let identity = json!({"request": request, "project_id": project, "actor_id": actor.id});
    let receipt = json!({"identity": identity, "node_id": request.node_id,
        "environment": DESKTOP_PG_ENVIRONMENT, "source": SOURCE, "template_digest": TEMPLATE,
        "admitted_at_ms": (state.clock)().timestamp_millis()});

    let mut tx = state.store.pool.begin().await.map_err(db)?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('aq-inline-artifact-quota-v1',0))")
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    lock_binding(&mut tx).await?;
    let saved: Option<Option<Value>> = sqlx::query_scalar(
        "SELECT desktop_pg_repair FROM environment_versions WHERE environment_id=$1 AND version=$2",
    )
    .bind(NAME)
    .bind(VERSION)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?;
    if let Some(saved) = saved {
        return match saved {
            Some(prior) if prior["identity"] == identity => Ok(Json(prior)),
            _ => Err(conflict("desktop-pg environment version already exists")),
        };
    }
    let record = current_locked(&mut tx, project).await?;
    if record.revision != request.expected_revision {
        return Err(conflict("project revision changed"));
    }
    let binding = record.binding;
    let projects = &state.config.projects;
    if !binding.enabled
        || !binding.allowed_environments.iter().any(|e| e == SOURCE)
        || !projects.hosted_git_postgres_projects.contains(&project)
        || !binding.eligible_node(projects, request.node_id)
        || projects.hosted_git_postgres_nodes.get(&request.node_id) != Some(&request.boot_id)
    {
        return Err(conflict(
            "project or node is outside the approved PostgreSQL 17 scope",
        ));
    }
    let ready: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM nodes n JOIN execution_nodes e ON e.node_id=n.id
          JOIN environment_ready r ON r.node_id=n.id AND r.boot_id=$2
          WHERE n.id=$1 AND n.revoked_at IS NULL AND e.state#>>'{identity,boot_id}'=$2::text
            AND r.digests ? $3)",
    )
    .bind(request.node_id)
    .bind(request.boot_id)
    .bind(TEMPLATE)
    .fetch_one(&mut *tx)
    .await
    .map_err(db)?;
    if !ready {
        return Err(conflict(
            "approved boot has no PostgreSQL template readiness report",
        ));
    }
    let boot = crate::profiled_execution::definitions::boot_environments(&state);
    if boot.definitions.iter().any(|(r, _)| {
        (r.id.as_str() == NAME && r.version.as_str() == VERSION)
            || r.version.as_str().ends_with("+postgres17-canary@4")
    }) || boot.templates.is_some_and(|t| {
        t.entries()
            .any(|(id, version, _)| id == NAME && version == VERSION)
    }) {
        return Err(conflict(
            "desktop-pg environment version conflicts with boot definitions",
        ));
    }
    let occupied: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM admission_artifacts WHERE descriptor->>'kind'='definition'
            AND ((descriptor#>>'{artifact,id}'=$1 AND descriptor#>>'{artifact,version}'=$2)
              OR right(descriptor#>>'{artifact,version}', length($3))=$3))
          OR EXISTS (SELECT FROM provider_generated_definitions
            WHERE (artifact_id=$1 AND version=$2) OR right(version,length($3))=$3)
          OR EXISTS (SELECT FROM project_execution_bindings WHERE binding->'allowed_environments' ? $4)
          OR EXISTS (SELECT FROM project_execution_binding_history
            WHERE record#>'{binding,allowed_environments}' ? $4)",
    ).bind(NAME).bind(VERSION).bind("+postgres17-canary@4").bind(DESKTOP_PG_ENVIRONMENT)
        .fetch_one(&mut *tx).await.map_err(db)?;
    if occupied {
        return Err(conflict(
            "desktop-pg environment version has a prior identity or approval",
        ));
    }
    let inserted = sqlx::query(
        "INSERT INTO environment_versions(environment_id,version,project_id,template_digest,image,provides,
            platform_text,toolchain,warm,harnesses,recipe_sha256,base_digest,admitted_at,recipe_blob_id,
            merged_at_ms,desktop_pg_repair)
         SELECT v.environment_id,$1,v.project_id,v.template_digest,v.image,v.provides||'[\"desktop-pg\"]'::jsonb,
            v.platform_text,v.toolchain,v.warm,v.harnesses,v.recipe_sha256,v.base_digest,v.admitted_at,
            v.recipe_blob_id,v.merged_at_ms,$2
         FROM environment_versions v JOIN environment_versions original
           ON original.environment_id=v.environment_id AND original.version='2'
         WHERE v.environment_id=$3 AND v.version='3' AND v.project_id=$4 AND v.template_digest=$5
           AND v.image ~ '^[^@]+@sha256:[0-9a-f]{64}$' AND split_part(v.image,'@',2)=$5
           AND v.provides ? 'postgres' AND NOT v.provides ? 'desktop-pg'
           AND jsonb_array_length(v.provides)<32
           AND to_jsonb(original)-'version'=to_jsonb(v)-'version'
         ON CONFLICT (environment_id,version) DO NOTHING",
    ).bind(VERSION).bind(&receipt).bind(NAME).bind(project).bind(TEMPLATE)
        .execute(&mut *tx).await.map_err(db)?;
    if inserted.rows_affected() != 1 {
        return Err(conflict(
            "reviewed PostgreSQL 17 source or unused version unavailable",
        ));
    }
    tx.commit().await.map_err(db)?;
    Ok(Json(receipt))
}
