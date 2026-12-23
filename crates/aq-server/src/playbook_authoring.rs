//! Playbook authoring (spec 0013): the server side of `aq-playbook-authoring`.
//! The crate does the work; this says where the engine, the grants, internal
//! work and the clock are.
use crate::playbooks::{domain::GrantScope, driver::Driver};
use crate::{AppState, authz::RequireOwner, error::AppError};
use aq_playbook_authoring::{self as authoring, Error, Result, SourceKind, SourceRecord};
use serde_json::Value;
use sqlx::types::Json;
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

pub type Deployment = authoring::deploy::Deployment<Driver>;

fn engine(e: crate::playbooks::domain::Error) -> Error {
    Error::Conflict(format!("The playbook engine refused: {e}"))
}

type Grant = (Uuid, i64, Json<BTreeSet<String>>, Option<i64>);
async fn grant_row(state: &AppState, source: &str) -> Result<Option<Grant>> {
    Ok(sqlx::query_as(
        "SELECT grant_id,revision,capabilities,revoked_at_ms FROM playbook_source_grants WHERE source_id=$1",
    )
    .bind(source)
    .fetch_optional(&state.store.pool)
    .await?)
}

fn scope(driver: &Driver, capabilities: &BTreeSet<String>) -> GrantScope {
    let namespace = &driver.service.namespace;
    GrantScope {
        workspace_id: namespace.workspace_id,
        project_id: namespace.project_id,
        recipients: vec![],
        capabilities: capabilities.clone(),
    }
}

async fn reactivate_binding(
    state: &AppState,
    driver: &Driver,
    source: &str,
    grant: Uuid,
) -> Result<()> {
    let binding: Option<String> =
        sqlx::query_scalar("SELECT binding FROM playbook_sources WHERE id=$1")
            .bind(source)
            .fetch_optional(&state.store.pool)
            .await?;
    let Some(binding) = binding else {
        return Ok(());
    };
    let current = driver
        .binding_activation(binding.clone())
        .await
        .map_err(engine)?;
    if let Some(current) = current
        && let Err(error) = driver.activate(binding, current.artifact, grant, 1).await
    {
        tracing::warn!(
            source,
            ?error,
            "the playbook in effect is not allowed by the new grant"
        );
    }
    Ok(())
}

impl authoring::Host for AppState {
    async fn markdown(&self, source: &SourceRecord) -> Result<(String, u64)> {
        let stored = match source.kind {
            SourceKind::Registered => {
                authoring::stored_markdown(&self.store.pool, &source.id).await?
            }
            SourceKind::Builtin => aq_role_settings::document_of(&self.store.pool, &source.id)
                .await
                .map_err(|e| Error::Host(e.to_string()))?
                .map(|(markdown, revision)| (markdown, u64::try_from(revision).unwrap_or(0))),
        };
        stored.ok_or_else(|| Error::Host(format!("{} has no document yet", source.id)))
    }
    async fn facts(&self, source: &SourceRecord) -> Result<BTreeMap<String, Value>> {
        let mut facts = BTreeMap::new();
        for name in &source.facts {
            if name != authoring::builtin::ROUTING_OPTIONS {
                return Err(Error::Host(format!("there is no fact provider {name}")));
            }
            // What Settings offers: the facts `levels`, `level_descriptions`, `offers`,
            // `harnesses`, `providers`.
            let options = crate::routing::options(self).await;
            facts.extend(options.map_err(|e| Error::Host(format!("{e:?}")))?.facts());
        }
        Ok(facts)
    }
}

impl authoring::Deployer for AppState {
    async fn active_artifacts(
        &self,
        bindings: &[String],
    ) -> Result<BTreeMap<String, authoring::model::Artifact>> {
        #[cfg(feature = "scoped_playbooks")]
        {
            let rows: Vec<(String, Json<authoring::model::Artifact>)> = sqlx::query_as(
                "SELECT s.binding,r.artifact FROM playbook_sources s JOIN playbook_authoring_runs r ON r.source_id=s.id AND r.active WHERE s.binding=ANY($1) AND s.deleted_at_ms IS NULL"
            ).bind(bindings).fetch_all(&self.store.pool).await?;
            Ok(rows
                .into_iter()
                .map(|(binding, artifact)| (binding, artifact.0))
                .collect())
        }
        #[cfg(not(feature = "scoped_playbooks"))]
        {
            let driver = self.internal_work.authoring().driver()?;
            driver.active_artifacts(bindings).await.map_err(engine)
        }
    }
    async fn install(&self, artifact: &authoring::model::Artifact) -> Result<()> {
        let driver = self.internal_work.authoring().driver()?;
        driver.install(artifact.clone()).await.map_err(engine)
    }
    async fn ensure_grant(
        &self,
        source: &str,
        capabilities: &BTreeSet<String>,
    ) -> Result<(Uuid, i64)> {
        let driver = self.internal_work.authoring().driver()?;
        let (service, pool) = (&driver.service, &self.store.pool);
        let owner = service.namespace.owner_user_id;
        let mut replaced = None;
        if let Some((id, revision, held, revoked)) = grant_row(self, source).await? {
            // Live in this namespace generation, with these abilities: reuse.
            let live: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM playbook_grants WHERE grant_id=$1 AND namespace_id=$2 AND generation=$3 AND revoked_at_ms IS NULL)")
                .bind(id).bind(service.namespace.namespace_id).bind(service.namespace.generation)
                .fetch_one(pool).await?;
            if live && revoked.is_none() && held.0 == *capabilities {
                return Ok((id, revision));
            }
            replaced = live.then_some(id);
        }
        let id = Uuid::new_v4();
        // The engine's error names no request: say which grant, on which profile.
        (service.source_grant(id, scope(&driver, capabilities)).await).map_err(|e| {
            let profile = service.profile.config_name();
            Error::Conflict(format!(
                "The playbook engine refused: {e} (a grant of {capabilities:?} for {source} on {profile})"
            ))
        })?;
        sqlx::query("INSERT INTO playbook_source_grants(source_id,grant_id,revision,capabilities,created_at_ms) VALUES($1,$2,1,$3,$4) ON CONFLICT(source_id) DO UPDATE SET grant_id=EXCLUDED.grant_id,revision=1,capabilities=EXCLUDED.capabilities,created_at_ms=EXCLUDED.created_at_ms,revoked_at_ms=NULL")
            .bind(source).bind(id).bind(Json(capabilities)).bind(authoring::Server::now_ms(self))
            .execute(pool).await?;
        if let Some(old) = replaced {
            // What runs now moves to the new grant before the old one goes, so
            // a playbook in effect keeps working while its successor is
            // written. When the new abilities no longer cover it, it stops.
            reactivate_binding(self, &driver, source, id).await?;
            service.revoke(owner, old).await.map_err(engine)?;
        }
        Ok((id, 1))
    }
    async fn revoke_grant(&self, source: &str) -> Result<()> {
        #[cfg(feature = "scoped_playbooks")]
        {
            // An uncompiled library draft can be deleted before an engine
            // is configured. Only a live grant needs an owning runtime.
            let ids: Vec<(Uuid, Uuid, i64)> = sqlx::query_as("SELECT grant_id, namespace_id, generation FROM playbook_project_grants JOIN playbook_grants USING(grant_id) WHERE source_id=$1 AND revoked_at_ms IS NULL")
                .bind(source).fetch_all(&self.store.pool).await?;
            for (id, namespace, generation) in ids {
                let driver = self.internal_work.authoring().driver()?;
                let ns = &driver.service.namespace;
                if (ns.namespace_id, ns.generation) != (namespace, generation) {
                    continue;
                }
                driver
                    .service
                    .revoke(ns.owner_user_id, id)
                    .await
                    .map_err(engine)?;
            }
        }
        let Some((id, _, _, None)) = grant_row(self, source).await? else {
            return Ok(());
        };
        let driver = self.internal_work.authoring().driver()?;
        let owner = driver.service.namespace.owner_user_id;
        driver.service.revoke(owner, id).await.map_err(engine)?;
        sqlx::query("UPDATE playbook_source_grants SET revoked_at_ms=$2 WHERE source_id=$1")
            .bind(source)
            .bind(authoring::Server::now_ms(self))
            .execute(&self.store.pool)
            .await?;
        Ok(())
    }
    async fn activate(&self, source: &str, binding: &str, digest: &str) -> Result<()> {
        let driver = self.internal_work.authoring().driver()?;
        #[cfg(feature = "scoped_playbooks")]
        let _ = (source, binding);
        #[cfg(not(feature = "scoped_playbooks"))]
        let Some((grant, revision, held, None)) = grant_row(self, source).await? else {
            return Err(Error::Conflict(format!("{source} has no grant")));
        };
        #[cfg(feature = "scoped_playbooks")]
        {
            let artifact: Json<authoring::model::Artifact> = sqlx::query_scalar("SELECT artifact FROM playbook_authoring_runs WHERE artifact_digest=$1 AND status='saved' ORDER BY id DESC LIMIT 1")
                .bind(digest).fetch_one(&self.store.pool).await?;
            driver
                .reconcile_projects(None, &[artifact.0], &[])
                .await
                .map_err(engine)
        }
        #[cfg(not(feature = "scoped_playbooks"))]
        let authority =
            (driver.service.profile).authority(grant, revision, &scope(&driver, &held.0));
        #[cfg(not(feature = "scoped_playbooks"))]
        {
            let current = driver
                .binding_activation(binding.into())
                .await
                .map_err(engine)?;
            if current.is_some_and(|a| {
                a.artifact == digest && Some(&a.authority) == authority.as_ref().ok()
            }) {
                // Already there: make sure the server's own record of it exists.
                let recorded = driver.service.binding_activated(binding, digest).await;
                return recorded.map_err(engine);
            }
            let activated = driver
                .activate(binding.into(), digest.into(), grant, revision)
                .await;
            activated.map(drop).map_err(engine)
        }
    }

    async fn publish_family(
        &self,
        source: &str,
        artifacts: &[authoring::model::Artifact],
        removed: &[String],
    ) -> Result<()> {
        let driver = self.internal_work.authoring().driver()?;
        #[cfg(feature = "scoped_playbooks")]
        {
            driver
                .reconcile_projects(Some(source), artifacts, removed)
                .await
                .map_err(engine)
        }
        #[cfg(not(feature = "scoped_playbooks"))]
        {
            let Some((grant, revision, _, None)) = grant_row(self, source).await? else {
                return Err(Error::Conflict(format!("{source} has no grant")));
            };
            driver
                .publish_family(artifacts, removed, grant, revision)
                .await
                .map_err(engine)
        }
    }
}

impl authoring::Server for AppState {
    #[cfg(feature = "scoped_playbooks")]
    fn supervisor(&self, extensions: &axum::http::Extensions) -> Option<(Uuid, Option<Uuid>)> {
        aq_supervisor_control::read::delegated_supervisor(extensions)
            .map(|s| (s.actor_id, s.project_id))
    }
    #[cfg(feature = "scoped_playbooks")]
    async fn compile_notice(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        project: Option<Uuid>,
        body: &str,
    ) -> Result<()> {
        // Compile feedback belongs to this project's inbox. Keep it pending
        // while the inbox is unavailable instead of taking the generic fallback.
        if let Some(id) = project {
            sqlx::query("SELECT conversation_id FROM supervisor_conversation_ids WHERE project_id=$1 FOR SHARE")
                .bind(id).fetch_one(&mut **tx).await?;
        }
        crate::agent_access::supervisor_conversation::system_message_in(
            tx,
            project,
            body,
            self.now_ms() as u64,
        )
        .await
        .map(drop)
        .map_err(|_| Error::Host("Supervisor inbox unavailable".into()))
    }
    async fn config(&self) -> Result<authoring::Config> {
        let mut conn = self.store.pool.acquire().await?;
        let limits = aq_role_settings::authoring_limits(&mut conn).await?;
        Ok(limits.0)
    }
    fn routing_host10(&self) -> Option<authoring::continuity::Target> {
        let driver = self.internal_work.authoring().driver().ok()?;
        let service = &driver.service;
        service.profile.is_delivery().then(|| {
            authoring::continuity::Target::new(
                service.namespace.namespace_id,
                service.namespace.generation,
                service.installation_routing,
                aq_playbook_domain::host10::ResultFacts::default().output(),
            )
        })
    }
    fn delivery(&self) -> Option<SourceRecord> {
        let driver = self.internal_work.authoring().driver().ok()?;
        let environments = driver.service.profile.has_environments();
        Some(authoring::builtin::delivery(environments))
    }
    fn now_ms(&self) -> i64 {
        (self.clock)().timestamp_millis()
    }
    fn reinstalls(&self) -> authoring::complete::reinstall::Reinstalls {
        self.internal_work.authoring().reinstalls().clone()
    }
    async fn submit(&self, id: Uuid, request: &aq_internal_work::Request) -> Result<()> {
        let submitted = self.internal_work.submit_as(id, request).await;
        submitted
            .map(drop)
            .map_err(authoring::complete::internal_error)
    }
}

impl From<Error> for AppError {
    fn from(e: Error) -> Self {
        match e {
            Error::Invalid(m) => Self::BadRequest(m),
            Error::Conflict(m) | Error::Host(m) => Self::Conflict(m),
            Error::NotFound(m) => Self::NotFound(m),
            Error::Database(e) => crate::error::db(e),
            Error::Corrupt => Self::Internal,
        }
    }
}

pub(crate) fn admin_routes() -> axum::Router<AppState> {
    authoring::http::routes::<AppState, RequireOwner, AppError>()
}
