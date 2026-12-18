//! Hosted PostgreSQL identity and boot evidence shared by placement and dispatch.
use super::{Catalog, PgPool, Uuid, WorkerScope, entries};

mod inspection;
pub use inspection::{Component, ComponentState, NodeEvidence, inspect};

pub const DESKTOP_PG_ENVIRONMENT: &str = "postgres17-canary@4";

/// This conflict applies to every worker. Check before a node-specific refusal
/// can mask it, and before asking Git for a source export. The immutable
/// retention check under the quota lock remains authoritative.
pub async fn hosted_definition_conflict(pool: &PgPool, environment: &str) -> sqlx::Result<bool> {
    let (id, version) = environment
        .split_once('@')
        .ok_or_else(|| sqlx::Error::Protocol("missing hosted environment version".into()))?;
    let Some((digest, body)) = crate::admitted_definition(pool, id, version).await? else {
        return Ok(false);
    };
    sqlx::query_scalar(
        "SELECT EXISTS (
            SELECT FROM admission_artifacts
            WHERE body IS NOT NULL AND descriptor->>'kind'='definition'
              AND descriptor#>>'{artifact,id}'=$1 AND descriptor#>>'{artifact,version}'=$2
              AND (content_digest IS DISTINCT FROM $3 OR body IS DISTINCT FROM $4)
         )",
    )
    .bind(id)
    .bind(version)
    .bind(digest.as_str())
    .bind(body.as_bytes())
    .fetch_one(pool)
    .await
}
pub async fn hosted_template_ready<'e>(
    executor: impl sqlx::PgExecutor<'e>,
    node: Uuid,
    boot: Uuid,
    project: Uuid,
    definition: &aq_admission::ArtifactRef,
) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS(
            SELECT 1 FROM environment_ready r JOIN environment_versions v
                ON r.digests ? v.template_digest
            WHERE r.node_id=$1 AND r.boot_id=$2
                AND v.environment_id=$3 AND v.version=$4 AND v.provides ? 'postgres'
                AND v.project_id=$6 AND (v.version='2' OR (v.version='3' AND EXISTS (
                    SELECT FROM environment_versions original
                    WHERE original.environment_id=v.environment_id AND original.version='2'
                      AND to_jsonb(original)-'version'=to_jsonb(v)-'version'
                )) OR (v.environment_id='postgres17-canary' AND v.version='4'
                    AND to_jsonb(v)#>>'{desktop_pg_repair,node_id}'=$1::text
                    AND v.provides ? 'desktop-pg'))
                AND NOT EXISTS (
                    SELECT FROM admission_artifacts a
                    WHERE a.body IS NOT NULL AND a.descriptor->>'kind'='definition'
                      AND a.descriptor#>>'{artifact,id}'=$3
                      AND a.descriptor#>>'{artifact,version}'=$4
                      AND a.content_digest IS DISTINCT FROM $5
                )
        )",
    )
    .bind(node)
    .bind(boot)
    .bind(definition.id.as_str())
    .bind(definition.version.as_str())
    .bind(definition.digest.as_str())
    .bind(project)
    .fetch_one(executor)
    .await
}

pub async fn ready(
    pool: &PgPool,
    scope: WorkerScope<'_>,
    catalog: &Catalog<'_>,
    environment: &str,
    needs: &[String],
    hosted_git: bool,
    now: i64,
) -> sqlx::Result<bool> {
    if !scope
        .binding
        .allowed_environments
        .iter()
        .any(|e| e == environment)
    {
        return Ok(false);
    }
    let container = aq_selection::ConfinementMode::Container.capability();
    for entry in entries(pool, scope, now).await? {
        if hosted_git
            && scope.projects.hosted_git_postgres_nodes.get(&entry.node) != Some(&entry.boot)
        {
            continue;
        }
        let Ok(harness) = serde_json::from_value::<aq_selection::InstalledHarness>(entry.harness)
        else {
            continue;
        };
        if harness
            .capabilities
            .iter()
            .any(|c| c.id.as_str() == container && c.version == 1)
            && catalog.is_admitted(environment, &harness.environment)
            && catalog.serves(&harness.environment, needs)
            && hosted_template_ready(
                pool,
                entry.node,
                entry.boot,
                scope.binding.project_id,
                &harness.environment,
            )
            .await?
        {
            return Ok(true);
        }
    }
    Ok(false)
}
