//! Read the same reviewed workspace scope for offers and placement checks.
//! Only the offer owner can freeze the returned scope.
use serde_json::Value;
use sqlx::{PgConnection, Row};
use uuid::Uuid;

pub const UNSUPPORTED: &str = "workspace_expansion_worker_unsupported";
#[cfg(feature = "project_environments")]
pub fn hosted_environment(allowed: &[String], metadata: &Value) -> &'static str {
    // Existing bindings keep their pinned version. The owner explicitly
    // replaces @2 with @3 to use the repaired identity.
    const ORIGINAL: &str = "postgres17-canary@2";
    const REPAIRED: &str = "postgres17-canary@3";
    let desktop_pg = aq_environments::hosted::DESKTOP_PG_ENVIRONMENT;
    if allowed.iter().any(|e| e == desktop_pg)
        && aq_project_policy::environments::needs(metadata)
            .iter()
            .any(|need| need == "desktop-pg")
    {
        desktop_pg
    } else if allowed.iter().any(|e| e == REPAIRED) && !allowed.iter().any(|e| e == ORIGINAL) {
        REPAIRED
    } else {
        ORIGINAL
    }
}
pub async fn supported(connection: &mut PgConnection) -> sqlx::Result<bool> {
    sqlx::query_scalar("SELECT to_regclass('task_workspace_offer_fences') IS NOT NULL")
        .fetch_one(connection)
        .await
}

#[derive(Clone)]
pub struct Scope {
    /// Durable requests, independent of worker availability.
    pub evidence: Value,
    blocker: Option<&'static str>,
    pub requires_workspace: bool,
    pub supported: bool,
    pub read_only_git: bool,
    /// Only the hosted project default requires a boot-pinned PostgreSQL node.
    pub hosted_postgres: bool,
    /// Services the offer is sealed with (with project environments, every
    /// requested one); frozen until the attempt ends.
    pub services: Vec<String>,
}

impl Scope {
    pub fn apply_project_defaults(
        &mut self,
        config: &aq_project_policy::ProjectConfig,
        project: Uuid,
        metadata: &Value,
        history_available: bool,
    ) {
        if metadata[aq_project_policy::USE_WORKSPACE_DEFAULTS].as_bool() == Some(false) {
            return;
        }
        self.hosted_postgres = config.hosted_git_postgres_projects.contains(&project);
        self.read_only_git = self.hosted_postgres || (self.supported && history_available);
        self.requires_workspace |= self.read_only_git;
        if self.hosted_postgres && !self.services.iter().any(|service| service == "postgres") {
            self.services.push("postgres".into());
        }
    }
    pub fn blocker(&self, capable: bool) -> Option<&'static str> {
        self.blocker.or_else(|| {
            if self.requires_workspace() && !capable {
                Some(UNSUPPORTED)
            } else {
                None
            }
        })
    }

    pub fn requires_workspace(&self) -> bool {
        self.requires_workspace
            && (self.blocker.is_some()
                || self.read_only_git
                || self.evidence["sources"]
                    .as_array()
                    .is_some_and(|s| !s.is_empty())
                || !self.services.is_empty())
    }

    #[cfg(feature = "project_environments")]
    pub fn service_needs(&self) -> &[String] {
        &self.services
    }
}

pub async fn scope(
    connection: &mut PgConnection,
    project: Uuid,
    task: Uuid,
) -> sqlx::Result<Scope> {
    if !supported(connection).await? {
        return Ok(Scope {
            evidence: serde_json::json!({"sources":[],"services":[]}),
            blocker: None,
            requires_workspace: false,
            supported: false,
            read_only_git: false,
            hosted_postgres: false,
            services: vec![],
        });
    }
    let row = sqlx::query(
        "WITH sources AS (
             SELECT s.*, p.project_id IS NOT NULL
                 AND p.binding->>'enabled'='true'
                 AND p.revision=s.project_revision
                 AND p.binding->>'repository_id'=s.repository_id::text
                 AND p.binding->>'repository_binding_generation'=s.binding_generation::text
                 AS current_binding
             FROM task_workspace_sources s
             LEFT JOIN project_execution_bindings p ON p.project_id=s.target_project_id
             WHERE s.home_project_id=$1 AND s.task_id=$2
         ), services AS (
             SELECT service FROM task_workspace_services WHERE home_project_id=$1 AND task_id=$2
         )
         SELECT
             jsonb_build_object('sources',COALESCE((
                 SELECT jsonb_agg(to_jsonb(s)-'current_binding' ORDER BY s.target_project_id)
                 FROM sources s WHERE s.state='approved'
             ),'[]'::jsonb),'services',COALESCE((
                 SELECT jsonb_agg(service ORDER BY service) FROM services
             ),'[]'::jsonb)) AS evidence,
             EXISTS(SELECT 1 FROM task_workspace_creations
                    WHERE home_project_id=$1 AND task_id=$2) AS creation_pending,
             EXISTS(SELECT 1 FROM sources WHERE state='denied') AS denied,
             EXISTS(SELECT 1 FROM sources WHERE state='pending') AS pending,
             EXISTS(SELECT 1 FROM sources WHERE state='approved' AND current_binding IS NOT TRUE) AS stale,
             EXISTS(SELECT 1 FROM sources) OR EXISTS(SELECT 1 FROM services) AS required",
    )
    .bind(project)
    .bind(task)
    .fetch_one(connection)
    .await?;
    let evidence: Value = row.get("evidence");
    let services = evidence["services"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    Ok(Scope {
        evidence,
        services,
        blocker: match (
            row.get("creation_pending"),
            row.get("denied"),
            row.get("pending"),
            row.get("stale"),
        ) {
            (true, _, _, _) => Some("workspace_creation_pending"),
            (_, true, _, _) => Some("workspace_expansion_approval_denied"),
            (_, _, true, _) => Some("workspace_expansion_approval_pending"),
            (_, _, _, true) => Some("workspace_expansion_binding_stale"),
            _ => None,
        },
        requires_workspace: row.get("required"),
        supported: true,
        read_only_git: false,
        hosted_postgres: false,
    })
}
