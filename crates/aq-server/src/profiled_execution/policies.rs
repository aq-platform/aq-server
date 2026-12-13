//! Startup-owned source-policy installation. No user identity is borrowed and no
//! worker request can install configuration. Omitted policies remain tombstones.
use super::config::{ProfiledConfig, ProjectPolicyRecord};
use crate::{AppState, error::AppError};
use aq_admission::Digest;
use serde::{Deserialize, Serialize};
use sqlx::Row;
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;
const OWNER_KEY: &str = "profiled_policy_configuration_v1";
const MAX_RETAINED: usize = 1024;
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfigurationOwner {
    schema_version: u32,
    revision: u64,
    configuration_digest: Digest,
}
impl ConfigurationOwner {
    fn decode(value: &str) -> Result<Self, AppError> {
        if value.len() > 4096 {
            return Err(AppError::Internal);
        }
        serde_json::from_str(value).map_err(|_| AppError::Internal)
    }
    fn require_installable(&self, revision: u64, digest: &Digest) -> Result<(), AppError> {
        if self.schema_version != 1 || self.revision == 0 || self.revision > i64::MAX as u64 {
            return Err(AppError::Internal);
        }
        if revision < self.revision
            || (revision == self.revision && digest != &self.configuration_digest)
        {
            return Err(conflict(
                "profiled configuration revision is stale or has changed content",
            ));
        }
        Ok(())
    }
}
#[derive(Debug, PartialEq, Eq)]
pub struct InstallReport {
    pub configured: bool,
    pub revision: Option<u64>,
    pub installed: u32,
    pub disabled: u32,
    pub unbound: u32,
}
impl InstallReport {
    fn new(revision: Option<u64>) -> Self {
        Self {
            configured: revision.is_some(),
            revision,
            installed: 0,
            disabled: 0,
            unbound: 0,
        }
    }
    fn count_written(&mut self, enabled: bool) {
        if enabled {
            self.installed += 1;
        } else {
            self.disabled += 1;
        }
    }
}
fn conflict(message: &str) -> AppError {
    AppError::Conflict(message.into())
}
use crate::error::db;
/// A policy omitted from a higher revision is kept as a disabled tombstone.
fn retired(
    prior: &ProjectPolicyRecord,
    revision: u64,
    configuration_digest: &Digest,
) -> ProjectPolicyRecord {
    ProjectPolicyRecord {
        revision,
        configuration_digest: configuration_digest.clone(),
        enabled: false,
        ..prior.clone()
    }
}
/// Call before dispatch and after newly configured projects become bound. Same
/// revision/content is idempotent; a higher explicit revision retires omissions.
/// Removing the config section is a local no-op, not global policy retirement.
/// To retire all policies install a higher revision with an empty projects list.
pub async fn install(state: &AppState) -> Result<InstallReport, AppError> {
    let Some(config) = state.config.profiled_execution.as_deref() else {
        return Ok(InstallReport::new(None));
    };
    config
        .validate()
        .map_err(|_| conflict("invalid profiled policy configuration"))?;
    let configuration_digest = config
        .configuration_digest()
        .map_err(|_| AppError::Internal)?;
    let configured: BTreeMap<_, _> = config
        .projects
        .iter()
        .map(|p| {
            let record = p.record(config.revision, configuration_digest.clone());
            (p.project_id, record)
        })
        .collect();
    let mut tx = begin_install(state).await?;
    let _changed =
        require_installable_owner(&mut tx, config.revision, &configuration_digest).await?;
    #[cfg(feature = "research_loops")]
    if super::config::effective::tables(state) {
        super::project_execution::check_install(state, &mut tx, config, _changed).await?;
    }
    let old = load_policies(&mut tx, config.revision).await?;
    let requested: BTreeSet<_> = old.keys().chain(configured.keys()).copied().collect();
    let bound = bound_projects(&mut tx, &requested).await?;
    let new_count = configured
        .keys()
        .filter(|id| bound.contains(id) && !old.contains_key(id))
        .count();
    if old.len() + new_count > MAX_RETAINED {
        return Err(conflict("retained project policy quota exhausted"));
    }
    let mut report = InstallReport::new(Some(config.revision));
    for project in requested {
        let next = match configured.get(&project) {
            Some(_) if !bound.contains(&project) => {
                report.unbound += 1;
                continue;
            }
            Some(next) => next.clone(),
            None => retired(
                old.get(&project).ok_or(AppError::Internal)?,
                config.revision,
                &configuration_digest,
            ),
        };
        if store_policy(&mut tx, &next, old.get(&project)).await? {
            report.count_written(next.enabled);
        }
    }
    let owner = ConfigurationOwner {
        schema_version: 1,
        revision: config.revision,
        configuration_digest,
    };
    store_owner(&mut tx, &owner).await?;
    tx.commit().await.map_err(db)?;
    Ok(report)
}

/// Bounded installer transaction holding the process-wide installer lock.
pub(super) async fn begin_install(
    state: &AppState,
) -> Result<sqlx::Transaction<'static, sqlx::Postgres>, AppError> {
    let mut tx = state.store.pool.begin().await.map_err(db)?;
    sqlx::query("SET LOCAL lock_timeout='2s'")
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    sqlx::query("SET LOCAL statement_timeout='3s'")
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    sqlx::query(
        "SELECT pg_advisory_xact_lock(hashtextextended('aq-profiled-policy-install-v1',0))",
    )
    .execute(&mut *tx)
    .await
    .map_err(db)?;
    Ok(tx)
}

/// Locks the installed configuration owner and rejects stale or changed content.
async fn require_installable_owner(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    revision: u64,
    configuration_digest: &Digest,
) -> Result<bool, AppError> {
    let previous: Option<String> =
        sqlx::query_scalar("SELECT value FROM meta WHERE key=$1 FOR UPDATE")
            .bind(OWNER_KEY)
            .fetch_optional(&mut **tx)
            .await
            .map_err(db)?;
    let Some(previous) = previous else {
        return Ok(true);
    };
    let previous = ConfigurationOwner::decode(&previous)?;
    previous.require_installable(revision, configuration_digest)?;
    Ok(previous.revision != revision)
}

/// Project predicates precede source rows in the admission lock order.
/// Missing projects are reported ineligible; no project binding is fabricated.
async fn bound_projects(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    requested: &BTreeSet<Uuid>,
) -> Result<BTreeSet<Uuid>, AppError> {
    let ids: Vec<_> = requested.iter().copied().collect();
    let bound:Vec<Uuid>=sqlx::query_scalar("SELECT project_id FROM project_execution_bindings WHERE project_id=ANY($1) ORDER BY project_id FOR SHARE").bind(&ids).fetch_all(&mut **tx).await.map_err(db)?;
    Ok(bound.into_iter().collect())
}

async fn store_owner(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    owner: &ConfigurationOwner,
) -> Result<(), AppError> {
    sqlx::query("INSERT INTO meta(key,value) VALUES($1,$2) ON CONFLICT(key) DO UPDATE SET value=EXCLUDED.value").bind(OWNER_KEY).bind(serde_json::to_string(owner).map_err(|_|AppError::Internal)?).execute(&mut **tx).await.map_err(db)?;
    Ok(())
}

/// Returns whether a policy was written; exact same-revision replay is a no-op.
async fn store_policy(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    next: &ProjectPolicyRecord,
    prior: Option<&ProjectPolicyRecord>,
) -> Result<bool, AppError> {
    let reference = next.artifact().map_err(|_| AppError::Internal)?;
    let body = serde_json::to_value(next).map_err(|_| AppError::Internal)?;
    if serde_json::to_vec(&body)
        .map_err(|_| AppError::Internal)?
        .len()
        > 65536
    {
        return Err(conflict("project policy record bound"));
    }
    if let Some(prior) = prior {
        let old_reference = prior.artifact().map_err(|_| AppError::Internal)?;
        if prior.revision == next.revision {
            if old_reference != reference {
                return Err(conflict("project policy changed at the same revision"));
            }
            return Ok(false);
        }
        sqlx::query("UPDATE admission_source_policies SET revision=$2,policy_digest=$3,policy=$4 WHERE project_id=$1").bind(next.project_id).bind(next.revision as i64).bind(reference.digest.as_str()).bind(body).execute(&mut **tx).await.map_err(db)?;
    } else {
        sqlx::query("INSERT INTO admission_source_policies(project_id,revision,policy_digest,policy) VALUES($1,$2,$3,$4)").bind(next.project_id).bind(next.revision as i64).bind(reference.digest.as_str()).bind(body).execute(&mut **tx).await.map_err(db)?;
    }
    Ok(true)
}

/// Fence the complete installed configuration, including runtime allowlists.
/// Caller holds the node lock and must call before taking project/policy locks:
/// the installer owns configuration -> project -> policy lock order.
pub async fn fence_configuration_locked(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    config: &ProfiledConfig,
) -> Result<(), AppError> {
    let value: String = sqlx::query_scalar("SELECT value FROM meta WHERE key=$1 FOR SHARE")
        .bind(OWNER_KEY)
        .fetch_optional(&mut **tx)
        .await
        .map_err(db)?
        .ok_or_else(|| conflict("profiled configuration is not installed"))?;
    let owner = ConfigurationOwner::decode(&value)?;
    if owner.schema_version != 1
        || owner.revision != config.revision
        || owner.configuration_digest
            != config
                .configuration_digest()
                .map_err(|_| AppError::Internal)?
    {
        return Err(conflict("profiled configuration is stale"));
    }
    Ok(())
}

async fn load_policies(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    revision: u64,
) -> Result<BTreeMap<Uuid, ProjectPolicyRecord>, AppError> {
    let rows=sqlx::query("SELECT project_id,revision,policy_digest,policy FROM admission_source_policies ORDER BY project_id LIMIT 1025").fetch_all(&mut **tx).await.map_err(db)?;
    if rows.len() > MAX_RETAINED {
        return Err(conflict("retained project policy quota exhausted"));
    }
    let mut old = BTreeMap::new();
    for row in rows {
        let project: Uuid = row.get("project_id");
        let prior: ProjectPolicyRecord = serde_json::from_value(row.get("policy"))
            .map_err(|_| conflict("existing source policy requires explicit owner migration"))?;
        let reference = prior.artifact().map_err(|_| AppError::Internal)?;
        if prior.project_id != project
            || prior.revision as i64 != row.get::<i64, _>("revision")
            || reference.digest.as_str() != row.get::<String, _>("policy_digest")
        {
            return Err(AppError::Internal);
        }
        if prior.revision > revision {
            return Err(conflict(
                "installed project policy is newer than configuration",
            ));
        }
        old.insert(project, prior);
    }
    Ok(old)
}
