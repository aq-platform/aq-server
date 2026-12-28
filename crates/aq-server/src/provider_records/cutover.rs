//! One-time import of the provider catalog, serialized with registry writes.
use super::{apply_rates, build};
use crate::{
    config::{Config, validate_quota_accounts},
    intelligence::config::{CredentialConfig, SourcePolicy},
    profiled_execution::definitions::Definition,
    store::Store,
};
use anyhow::{Context, Result, bail};
use aq_admission::ArtifactKind;
use aq_provider_records::{self as records, Machines, Spec, store};
use aq_selection::{ArtifactRef, CredentialKind, InstalledHarness};
use sqlx::{PgConnection, types::Json};
use std::sync::Arc;
use uuid::Uuid;

const SECTIONS: &[(&str, &[&str])] = &[
    ("intelligence.credentials", &["intelligence", "credentials"]),
    (
        "intelligence.qualified_harnesses",
        &["intelligence", "qualified_harnesses"],
    ),
    (
        "intelligence.accounting.sources",
        &["intelligence", "accounting", "sources"],
    ),
    (
        "profiled_execution.definition_bodies",
        &["profiled_execution", "definition_bodies"],
    ),
];

/// Hold the input until the database says whether startup may read it.
#[derive(Clone, Default)]
pub(crate) struct LegacySections(Vec<(&'static str, toml::Value)>);

impl std::fmt::Debug for LegacySections {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list()
            .entries(self.0.iter().map(|(name, _)| name))
            .finish()
    }
}

impl LegacySections {
    pub(crate) fn extract(table: &mut toml::Table) -> Self {
        fn take(table: &mut toml::Table, path: &[&str]) -> Option<toml::Value> {
            let (key, rest) = path.split_first()?;
            if rest.is_empty() {
                return table.remove(*key);
            }
            take(table.get_mut(*key)?.as_table_mut()?, rest)
        }
        Self(
            SECTIONS
                .iter()
                .filter_map(|&(name, path)| take(table, path).map(|value| (name, value)))
                .collect(),
        )
    }

    fn import_into(self, config: &mut Config) -> Result<()> {
        for (name, value) in self.0 {
            let invalid = || format!("invalid {name}");
            match name {
                "profiled_execution.definition_bodies" => {
                    let profiled = Arc::make_mut(
                        config
                            .profiled_execution
                            .as_mut()
                            .context("missing profiled_execution")?,
                    );
                    profiled.definition_bodies = value.try_into().with_context(invalid)?;
                    profiled.validate().map_err(anyhow::Error::msg)?;
                }
                _ => {
                    let registry = &mut Arc::make_mut(
                        config
                            .intelligence
                            .as_mut()
                            .context("missing intelligence")?,
                    )
                    .config;
                    match name {
                        "intelligence.credentials" => {
                            registry.credentials = value.try_into().with_context(invalid)?
                        }
                        "intelligence.qualified_harnesses" => {
                            registry.qualified_harnesses = value.try_into().with_context(invalid)?
                        }
                        "intelligence.accounting.sources" => {
                            registry.accounting.sources = value.try_into().with_context(invalid)?
                        }
                        _ => unreachable!("unknown cutover section"),
                    }
                }
            }
        }
        if let Some(intelligence) = &config.intelligence {
            intelligence.config.validate().map_err(anyhow::Error::msg)?;
        }
        Ok(())
    }

    fn configured_names(&self, config: &Config) -> String {
        let intelligence = config.intelligence.as_ref().map(|r| &r.config);
        let typed = [
            intelligence.is_some_and(|r| !r.credentials.is_empty()),
            intelligence.is_some_and(|r| !r.qualified_harnesses.is_empty()),
            intelligence.is_some_and(|r| !r.accounting.sources.is_empty()),
            config
                .profiled_execution
                .as_ref()
                .is_some_and(|p| !p.definition_bodies.is_empty()),
        ];
        SECTIONS
            .iter()
            .zip(typed)
            .filter_map(|(&(name, _), present)| {
                (present || self.0.iter().any(|(section, _)| *section == name)).then_some(name)
            })
            .collect::<Vec<_>>()
            .join(", ")
    }
}

#[derive(Default)]
struct Catalog {
    harnesses: Vec<InstalledHarness>,
    sources: Vec<SourcePolicy>,
    definitions: Vec<ArtifactRef>,
}

/// Import once, then build the normal runtime configuration from the records.
/// The deploy preflight and daemon startup use the same transaction.
pub async fn initialize(config: Config, store: &Store) -> Result<Config> {
    load_runtime(config, store, false).await
}

pub(crate) async fn initialize_read_only(config: Config, store: &Store) -> Result<Config> {
    load_runtime(config, store, true).await
}

async fn load_runtime(mut config: Config, store: &Store, read_only: bool) -> Result<Config> {
    let legacy = std::mem::take(&mut config.provider_cutover);
    let mut tx = store.pool.begin().await?;
    let has_cutover_table = if read_only {
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .execute(&mut *tx)
            .await?;
        sqlx::query_scalar("SELECT to_regclass('provider_config_cutover') IS NOT NULL")
            .fetch_one(&mut *tx)
            .await?
    } else {
        sqlx::query("SELECT pg_advisory_xact_lock(712009)")
            .execute(&mut *tx)
            .await?;
        true
    };
    let catalog = if has_cutover_table {
        sqlx::query_as::<_, (Json<_>, Json<_>, Json<_>)>(
            "SELECT harnesses,sources,definitions FROM provider_config_cutover WHERE singleton",
        )
        .fetch_optional(&mut *tx)
        .await?
    } else {
        None
    };
    let catalog = if let Some((Json(harnesses), Json(sources), Json(definitions))) = catalog {
        let names = legacy.configured_names(&config);
        if !names.is_empty() {
            bail!(
                "provider config was already imported; remove these sections from config.toml: {names}"
            );
        }
        Catalog {
            harnesses,
            sources,
            definitions,
        }
    } else {
        legacy.import_into(&mut config)?;
        if read_only {
            tx.rollback().await?;
            validate_quota_accounts(&config, config.intelligence.as_deref())
                .map_err(|(key, reason)| anyhow::anyhow!("{key}: {reason}"))?;
            return Ok(config);
        }
        import(&mut tx, &config).await?
    };
    hydrate(&mut tx, &mut config, catalog).await?;
    let stored = store::load(&mut tx).await?;
    let mut snapshot = build(&config, stored).map_err(|e| anyhow::anyhow!("{e:?}"))?;
    (snapshot.rate_revision, snapshot.rate_cards) = records::settings::rates(&mut tx).await?;
    apply_rates(&mut snapshot, config.intelligence.as_ref());
    validate_quota_accounts(&config, snapshot.registry.as_deref())
        .map_err(|(key, reason)| anyhow::anyhow!("{key}: {reason}"))?;
    if !read_only && let Some(registry) = &snapshot.registry {
        crate::intelligence::install_registry(&mut tx, registry)
            .await
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    }
    tx.commit().await?;
    config.provider_records.set(Arc::new(snapshot));
    Ok(config)
}

async fn import(conn: &mut PgConnection, config: &Config) -> Result<Catalog> {
    let mut catalog = Catalog::default();
    let time = chrono::Utc::now().timestamp_millis();
    if let Some(registry) = &config.intelligence {
        for credential in &registry.config.credentials {
            let enabled = credential.credential.enabled
                && aq_swarm_settings::providers::allows(conn, &credential.credential.provider)
                    .await?;
            store::insert(
                conn,
                Uuid::new_v4(),
                &spec(credential),
                Some((credential, enabled)),
                time,
            )
            .await
            .with_context(|| {
                format!(
                    "cannot import provider credential {}",
                    credential.credential.profile.id.as_str()
                )
            })?;
        }
        catalog
            .harnesses
            .clone_from(&registry.config.qualified_harnesses);
        catalog
            .sources
            .clone_from(&registry.config.accounting.sources);
    }
    let rates = config
        .intelligence
        .as_ref()
        .map_or(&[][..], |r| r.config.accounting.rate_cards.as_slice());
    records::settings::import_rates(conn, rates).await?;
    if let Some(profiled) = &config.profiled_execution {
        let bodies: Vec<_> = profiled
            .definition_bodies
            .iter()
            .map(|d| records::GeneratedDefinition {
                artifact: d.artifact().clone(),
                body: d.body().into(),
            })
            .collect();
        store::retain(conn, &bodies, time).await?;
        catalog.definitions = bodies.into_iter().map(|d| d.artifact).collect();
    }
    sqlx::query(
        "INSERT INTO provider_config_cutover(harnesses,sources,definitions) VALUES($1,$2,$3)",
    )
    .bind(Json(&catalog.harnesses))
    .bind(Json(&catalog.sources))
    .bind(Json(&catalog.definitions))
    .execute(conn)
    .await?;
    Ok(catalog)
}

async fn hydrate(conn: &mut PgConnection, config: &mut Config, catalog: Catalog) -> Result<()> {
    if let Some(registry) = &mut config.intelligence {
        let registry = Arc::make_mut(registry);
        registry.config.credentials.clear();
        registry.credentials.clear();
        registry.fingerprints.clear();
        registry.config.qualified_harnesses = catalog.harnesses;
        registry.config.accounting.sources = catalog.sources;
        registry.config.accounting.rate_cards.clear();
    } else if !catalog.harnesses.is_empty() || !catalog.sources.is_empty() {
        bail!("keep [intelligence] with its registry revision when removing imported sections");
    }
    if let Some(profiled) = &mut config.profiled_execution {
        let profiled = Arc::make_mut(profiled);
        profiled.definition_bodies.clear();
        for artifact in catalog.definitions {
            let (digest, body) =
                store::definition(conn, artifact.id.as_str(), artifact.version.as_str())
                    .await?
                    .context("imported public definition missing")?;
            if digest != artifact.digest.as_str() {
                bail!("imported public definition digest mismatch");
            }
            profiled.definition_bodies.push(
                Definition::new(artifact, ArtifactKind::Definition, body)
                    .map_err(anyhow::Error::msg)?,
            );
        }
        profiled.validate().map_err(anyhow::Error::msg)?;
    } else if !catalog.definitions.is_empty() {
        bail!(
            "keep [profiled_execution] with its runtime and policy settings when removing imported sections"
        );
    }
    Ok(())
}

fn spec(config: &CredentialConfig) -> Spec {
    let credential = &config.credential;
    let provider = &credential.provider;
    let kind = if config.local_endpoint {
        records::NONE_KIND
    } else {
        match (config.kind, provider.as_str()) {
            (CredentialKind::ApiKey, _) => "api_key",
            (CredentialKind::SubscriptionLogin, "anthropic") => "claude_oauth_token",
            (CredentialKind::SubscriptionLogin, "openai") => "codex_chatgpt_auth",
            (CredentialKind::SubscriptionLogin, "google") => "antigravity_oauth_token",
            (CredentialKind::SubscriptionLogin, _) => "subscription-login",
        }
    };
    Spec {
        provider: provider.clone(),
        credential_kind: kind.into(),
        account_reference: credential.account_reference.clone(),
        endpoint_reference: credential.endpoint_reference.clone(),
        machines: if config.allow_enrolled_nodes {
            Machines::all()
        } else {
            Machines::Only(config.allowed_node_ids.clone())
        },
        source_file: config.secret_file.clone(),
        local_endpoints: Vec::new(),
    }
}
