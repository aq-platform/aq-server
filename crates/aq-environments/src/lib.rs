//! Spec 0017 §6.3: environment versions live in the database, beside the
//! boot config's definitions and template allowlist (which seed the AQ base
//! and today's environment). Every reader of environment definitions and
//! templates goes through one [`Catalog`]. Empty without `project_environments`.
#![cfg(feature = "project_environments")]
use aq_admission::{ArtifactRef, Digest};
use aq_environment_templates::Allowlist;
use aq_project_policy::{ProjectBinding, environments as env};
use aq_role_settings::refusals::OfferRefusal;
use serde::Serialize;
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

mod agent;
mod harnesses;
pub mod hosted;
pub use harnesses::{Running, boot_adapter, listed};
pub mod commands;
pub mod git;
pub mod prebuilt;
pub mod qualify;
mod store;
pub use store::admitted_definition;
pub mod worker;

/// What the boot config holds: each definition's exact reference and body,
/// and the operator's template allowlist.
pub struct BootEnvironments<'a> {
    pub definitions: Vec<(&'a ArtifactRef, &'a str)>,
    pub templates: Option<&'a Allowlist>,
}
impl<'a> BootEnvironments<'a> {
    pub fn new(
        definitions: impl IntoIterator<Item = (&'a ArtifactRef, &'a str)>,
        templates: Option<&'a Allowlist>,
    ) -> Self {
        let definitions = definitions.into_iter().collect();
        Self {
            definitions,
            templates,
        }
    }
}
/// The template an environment runs: its image digest, and where to pull it
/// (none for a boot allowlist entry, which nodes already list).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Admitted {
    pub environment: String,
    pub version: String,
    pub digest: Digest,
    pub image: Option<String>,
}
/// An admitted version as nodes are told it (`GET /v1/worker/environments`).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AdmittedEnvironment {
    pub id: String,
    pub version: String,
    pub digest: String,
    pub image: String,
    pub harnesses: Value,
    pub warm: Value,
    /// The definition's reference `{id, version, digest}`: what a node lists
    /// for placement, so the offer path retains exactly that body.
    pub definition: Value,
}

pub struct Catalog<'a> {
    boot: Vec<(&'a ArtifactRef, &'a str)>,
    boot_templates: Vec<Admitted>,
    /// Newest first.
    versions: Vec<store::Version>,
    /// The boot docker-local adapters derived for each version.
    derived: Vec<harnesses::Derived>,
}
impl<'a> Catalog<'a> {
    /// Read on `db`: the fence passes its own transaction.
    pub async fn load<'e>(
        db: impl sqlx::PgExecutor<'e>,
        boot: &BootEnvironments<'a>,
    ) -> sqlx::Result<Self> {
        Ok(Self::new(boot, store::versions(db).await?))
    }
    /// The boot config's alone, for a store without the versions table.
    pub fn boot(boot: &BootEnvironments<'a>) -> Self {
        Self::new(boot, Vec::new())
    }
    fn new(boot: &BootEnvironments<'a>, versions: Vec<store::Version>) -> Self {
        let boot_templates = (boot.templates.into_iter().flat_map(Allowlist::entries))
            .map(|(name, version, digest)| Admitted {
                environment: name.into(),
                version: version.into(),
                digest: digest.clone(),
                image: None,
            })
            .collect();
        Self {
            boot: boot.definitions.clone(),
            boot_templates,
            derived: harnesses::derive_all(&boot.definitions, &versions),
            versions,
        }
    }
    /// Every definition `(id, version, body)`: the admitted versions, newest
    /// first, then the boot config's.
    pub fn definitions(&self) -> impl Iterator<Item = (&str, &str, &str)> {
        let admitted = (self.versions.iter()).map(|v| {
            let a = &v.admitted;
            (a.environment.as_str(), a.version.as_str(), v.body.as_str())
        });
        let boot = (self.boot.iter()).map(|(r, body)| (r.id.as_str(), r.version.as_str(), *body));
        admitted.chain(boot)
    }
    /// The exact body of the definition `reference` names, digest included.
    pub fn definition(&self, reference: &ArtifactRef) -> Option<&str> {
        let admitted = self.versions.iter().find(|v| {
            v.admitted.environment == reference.id.as_str()
                && v.admitted.version == reference.version.as_str()
                && v.body_digest == reference.digest
        });
        let derived = self.derived.iter().find(|d| d.artifact == *reference);
        (admitted.map(|v| v.body.as_str()))
            .or_else(|| derived.map(|d| d.body.as_str()))
            .or_else(|| {
                let boot = self.boot.iter().find(|(r, _)| *r == reference);
                boot.map(|(_, body)| *body)
            })
    }
    fn admitted(&self, environment: &str) -> Option<&store::Version> {
        self.versions.iter().find(|v| {
            (v.node.is_none() || environment.contains('@')) && matches(&v.admitted, environment)
        })
    }
    /// The template `environment` (`name` or `name@version`) runs: its
    /// admitted version (the newest for a bare name), else the one digest the
    /// boot allowlist pins it to; none when that names none or several.
    pub fn template(&self, environment: &str) -> Option<&Admitted> {
        if let Some(version) = self.admitted(environment) {
            return Some(&version.admitted);
        }
        let mut boot = (self.boot_templates.iter()).filter(|a| matches(a, environment));
        let first = boot.next()?;
        boot.all(|a| a.digest == first.digest).then_some(first)
    }
    /// What `environment` provides: an admitted one, what its version (the
    /// newest for a bare name) provides, so older versions do not narrow it;
    /// a boot one, what every definition of it provides.
    pub fn provides(&self, environment: &str) -> Vec<String> {
        match self.admitted(environment) {
            Some(v) => {
                let a = &v.admitted;
                let body = (a.environment.as_str(), a.version.as_str(), v.body.as_str());
                env::provided(environment, [body])
            }
            None => env::provided(environment, self.definitions()),
        }
    }
    /// Whether the exact definition `listed` (id, version and digest, as a
    /// node's inventory names it) is one this catalog holds and provides every
    /// one of `services`. A node listing another version or digest of the same
    /// environment does not serve them.
    pub fn serves(&self, listed: &ArtifactRef, services: &[String]) -> bool {
        if self.definition(listed).is_none() {
            return false;
        }
        let exact = format!("{}@{}", listed.id.as_str(), listed.version.as_str());
        let provided = self.provides(&exact);
        services.iter().all(|service| provided.contains(service))
    }
    /// Whether the inventory names the admitted definition, including its digest.
    pub fn is_admitted(&self, environment: &str, listed: &ArtifactRef) -> bool {
        self.admitted(environment)
            .and_then(harnesses::reference)
            .as_ref()
            == Some(listed)
    }
    /// Scoped versions require the exact project pin and the approved node.
    pub fn allows(
        &self,
        node: Uuid,
        binding: &ProjectBinding,
        environment: &str,
        listed: &ArtifactRef,
    ) -> bool {
        let (id, version) = hosted::DESKTOP_PG_ENVIRONMENT
            .split_once('@')
            .expect("versioned environment");
        if listed.id.as_str() != id || listed.version.as_str() != version {
            return true;
        }
        let exact = hosted::DESKTOP_PG_ENVIRONMENT;
        self.admitted(exact).is_none_or(|v| {
            v.node.is_none_or(|approved| {
                node == approved
                    && v.project == Some(binding.project_id)
                    && environment == exact
                    && binding.allowed_environments.iter().any(|e| e == exact)
                    && v.body_digest == listed.digest
            })
        })
    }
    /// The platform text the admitted version of `environment` carries; none
    /// for a boot environment, whose text the server ships.
    pub fn platform_text(&self, environment: &str) -> Option<&str> {
        self.admitted(environment)?.platform_text.as_deref()
    }
    /// Every admitted version, newest first, for nodes to pull and report.
    pub fn admitted_for_node(&self, node: Uuid) -> Vec<AdmittedEnvironment> {
        (self.versions.iter())
            .filter(|v| v.node.is_none_or(|approved| node == approved))
            .map(|v| AdmittedEnvironment {
                id: v.admitted.environment.clone(),
                version: v.admitted.version.clone(),
                digest: v.template.clone(),
                image: v.image.clone(),
                harnesses: v.harnesses.clone(),
                warm: v.warm.clone(),
                // The same reference its harness entries carry.
                definition: serde_json::json!(harnesses::reference(v)),
            })
            .collect()
    }
}
fn matches(admitted: &Admitted, environment: &str) -> bool {
    match environment.split_once('@') {
        Some((name, version)) => admitted.environment == name && admitted.version == version,
        None => admitted.environment == environment,
    }
}

/// Eligibility for choosing a live environment. A busy worker may serve the
/// task later. Registration, boot, project access and offer holds matter now.
#[derive(Clone, Copy)]
pub struct WorkerScope<'a> {
    pub binding: &'a ProjectBinding,
    pub projects: &'a aq_project_policy::ProjectConfig,
    pub offline_after_secs: u64,
    pub harnesses: Option<&'a [String]>,
}

struct Entry {
    node: Uuid,
    boot: Uuid,
    harness: Value,
}

async fn inventory(
    pool: &PgPool,
    scope: WorkerScope<'_>,
    now_ms: i64,
) -> sqlx::Result<Vec<(Uuid, ArtifactRef)>> {
    Ok(entries(pool, scope, now_ms)
        .await?
        .into_iter()
        .filter_map(|entry| {
            let reference = serde_json::from_value(entry.harness["environment"].clone()).ok()?;
            Some((entry.node, reference))
        })
        .collect())
}

async fn entries(pool: &PgPool, scope: WorkerScope<'_>, now_ms: i64) -> sqlx::Result<Vec<Entry>> {
    let cutoff = now_ms.saturating_sub(
        i64::try_from(scope.offline_after_secs)
            .unwrap_or(i64::MAX)
            .saturating_mul(1000),
    );
    let mut db = pool.acquire().await?;
    let rows: Vec<(Uuid, Uuid, Value)> = sqlx::query_as(
        "SELECT n.id, s.boot_id, s.snapshot->'harnesses'
         FROM intelligence_node_snapshots s
         JOIN nodes n ON n.id=s.node_id
         JOIN execution_nodes e ON e.node_id=n.id AND e.state#>>'{identity,boot_id}'=s.boot_id::text
         WHERE n.revoked_at IS NULL AND n.last_seen_at >= to_timestamp($2::bigint / 1000.0)
           AND s.snapshot#>>'{target,kind}'='worker'
           AND s.snapshot#>>'{target,node_id}'=n.id::text
           AND s.snapshot#>>'{target,boot_id}'=s.boot_id::text
           AND (s.snapshot->>'observed_at_ms')::bigint <= $1
           AND (s.snapshot->>'expires_at_ms')::bigint > $1",
    )
    .bind(now_ms)
    .bind(cutoff)
    .fetch_all(&mut *db)
    .await?;
    let mut listed = Vec::new();
    for (node, boot, harnesses) in rows {
        if !scope.binding.eligible_node(scope.projects, node)
            || aq_machine_control::offer_hold(&mut db, node)
                .await
                .map_err(|_| sqlx::Error::Protocol("cannot verify worker eligibility".into()))?
                .is_some()
        {
            continue;
        }
        for h in harnesses.as_array().into_iter().flatten() {
            if scope
                .harnesses
                .is_none_or(|allowed| allowed.iter().any(|name| h["harness"] == *name))
            {
                listed.push(Entry {
                    node,
                    boot,
                    harness: h.clone(),
                });
            }
        }
    }
    Ok(listed)
}

/// Capabilities provided by environments that an unexpired worker inventory
/// lists and this project permits. Require the exact definition digest, as placement does.
pub async fn live_services(
    pool: &PgPool,
    catalog: &Catalog<'_>,
    scope: WorkerScope<'_>,
    now_ms: i64,
) -> sqlx::Result<std::collections::BTreeSet<String>> {
    let binding = scope.binding;
    let environments = inventory(pool, scope, now_ms).await?;
    Ok(environments
        .into_iter()
        .filter(|(_, listed)| catalog.definition(listed).is_some())
        .filter_map(|(node, listed)| {
            let id = listed.id.as_str();
            let exact = format!("{id}@{}", listed.version.as_str());
            (catalog.allows(node, binding, &exact, &listed)
                && binding
                    .allowed_environments
                    .iter()
                    .any(|allowed| allowed == id || allowed == &exact))
            .then_some(exact)
        })
        .flat_map(|environment| catalog.provides(&environment))
        .collect())
}

/// Whether another eligible worker carries the requested definition and a
/// compatible harness together. The polling worker is checked again at offer.
pub async fn served(
    pool: &PgPool,
    catalog: &Catalog<'_>,
    scope: WorkerScope<'_>,
    environment: &str,
    services: &[String],
    now_ms: i64,
) -> sqlx::Result<bool> {
    Ok(inventory(pool, scope, now_ms)
        .await?
        .into_iter()
        .any(|(node, reference)| {
            (reference.id.as_str() == environment
                || format!("{}@{}", reference.id.as_str(), reference.version.as_str())
                    == environment)
                && catalog.allows(node, scope.binding, environment, &reference)
                && (services.is_empty() || catalog.serves(&reference, services))
        }))
}

async fn live_fits(
    pool: &PgPool,
    catalog: &Catalog<'_>,
    scope: WorkerScope<'_>,
    required: &[String],
    now_ms: i64,
) -> sqlx::Result<std::collections::BTreeSet<String>> {
    let mut fits = std::collections::BTreeSet::new();
    for (node, listed) in inventory(pool, scope, now_ms).await? {
        if catalog.serves(&listed, required) {
            let id = listed.id.as_str();
            for environment in [id.to_owned(), format!("{id}@{}", listed.version.as_str())] {
                if catalog.allows(node, scope.binding, &environment, &listed) {
                    fits.insert(environment);
                }
            }
        }
    }
    Ok(fits)
}

/// Spec 0017 §5.4: the default rule of [`env::place`], fed the profile's pin,
/// the current route (`routed`), the predecessor's still-allowed environment,
/// and what the catalog's definitions provide. `Err`
/// is the hold the task's work read shows.
#[allow(clippy::too_many_arguments)]
pub async fn place(
    pool: &PgPool,
    catalog: &Catalog<'_>,
    scope: WorkerScope<'_>,
    pinned: Option<&str>,
    routed: Option<&str>,
    needs: &[String],
    predecessor: Option<Uuid>,
    services: &[String],
    now_ms: i64,
) -> Result<(String, bool), OfferRefusal> {
    use aq_role_settings::environments::{listed, ran_in};
    let binding = scope.binding;
    // A retry keeps its predecessor's environment while a node still lists it.
    // A version every node has moved past (`name@1` after `name@2` replaced it)
    // can never run again, so the retry is placed afresh instead of waiting.
    let kept = match predecessor {
        Some(attempt) => match ran_in(pool, attempt).await {
            Some(e)
                if binding.allowed_environments.contains(&e) && listed(pool, &e, now_ms).await =>
            {
                Some(e)
            }
            _ => None,
        },
        None => None,
    };
    // Current routing and policy take precedence over a predecessor's placement.
    let anchor = routed.or(kept.as_deref());
    let fixed = || env::FixedEnvironments {
        pinned,
        kept: anchor,
    };
    let free = pinned.is_none() && anchor.is_none();
    // Only a workspace service can justify changing a fixed environment.
    // When placement is free, prefer a live definition covering every label.
    // Use one inventory read across the project's allowed environments.
    let required = if free { needs } else { services };
    let live = if required.is_empty() {
        None
    } else {
        live_fits(pool, catalog, scope, required, now_ms).await.ok()
    };
    let provides = |e: &str| {
        let mut labels = catalog.provides(e);
        if live.as_ref().is_some_and(|set| !set.contains(e)) {
            labels.retain(|label| !required.contains(label));
        }
        labels
    };
    // No complete live match: retain the catalog's actual missing labels
    // or wait for the selected definition to appear on a worker.
    let placed =
        env::place_with_services(binding, fixed(), needs, services, provides).or_else(|_| {
            env::place_with_services(binding, fixed(), needs, services, |e| catalog.provides(e))
        });
    placed.map_err(
        |env::Missing {
             environment,
             missing,
         }| OfferRefusal::EnvironmentMissingCapability {
            environment,
            missing,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn digest(c: char) -> String {
        std::iter::repeat_n(c, 64).collect()
    }
    fn version(id: &str, version: &str, c: char) -> store::Version {
        let template = format!("sha256:{}", digest(c));
        store::version((
            id.into(),
            version.into(),
            template.clone(),
            format!("registry.example/x@{template}"),
            json!(["rust"]),
            Some(format!("{id} {version}")),
            json!([]),
            json!([]),
            json!([]),
            None,
            None,
        ))
        .unwrap()
    }

    #[test]
    fn admitted_versions_shadow_the_boot_allowlist_and_a_bare_name_is_the_newest() {
        let allowlist = json!({"schema_version":1,"entries":[
            {"name":"ci","version":"1","image_digest":format!("sha256:{}", digest('a'))},
            {"name":"ci","version":"2","image_digest":format!("sha256:{}", digest('b'))},
            {"name":"dev","version":"1","image_digest":format!("sha256:{}", digest('c'))},
            {"name":"p.web","version":"0","image_digest":format!("sha256:{}", digest('c'))},
        ]});
        let allowlist = Allowlist::parse(allowlist.to_string().as_bytes()).unwrap();
        let boot = BootEnvironments {
            definitions: vec![],
            templates: Some(&allowlist),
        };
        let catalog = Catalog::new(
            &boot,
            vec![version("p.web", "2", 'e'), version("p.web", "1", 'd')],
        );
        let digest_of = |e| catalog.template(e).map(|a| a.digest.as_str().to_owned());
        assert_eq!(digest_of("p.web"), Some(digest('e')));
        assert_eq!(digest_of("p.web@1"), Some(digest('d')));
        assert_eq!(digest_of("dev"), Some(digest('c')));
        assert_eq!(digest_of("ci@2"), Some(digest('b')));
        assert_eq!(digest_of("ci"), None, "two boot digests are ambiguous");
        assert_eq!(digest_of("ci@3"), None);
        assert_eq!(catalog.platform_text("p.web"), Some("p.web 2"));
        assert_eq!(catalog.platform_text("dev"), None);
        assert_eq!(env::provided("p.web", catalog.definitions()), ["rust"]);
    }

    #[test]
    fn only_the_exact_listed_definition_serves_its_services() {
        let boot = BootEnvironments::new([], None);
        let mut newest = version("p.web", "2", 'e');
        newest.body = newest.body.replace(r#"["rust"]"#, r#"["postgres","rust"]"#);
        newest.body_digest = Digest::of(newest.body.as_bytes());
        let older = version("p.web", "1", 'd');
        let (new_ref, old_ref) = (
            harnesses::reference(&newest).unwrap(),
            harnesses::reference(&older).unwrap(),
        );
        let catalog = Catalog::new(&boot, vec![newest, older]);
        let postgres = ["postgres".to_string()];
        assert!(catalog.serves(&new_ref, &postgres));
        assert!(!catalog.serves(&old_ref, &postgres), "an older version");
        assert!(catalog.serves(&old_ref, &[]));
        let mut forged = new_ref.clone();
        forged.digest = old_ref.digest.clone();
        assert!(!catalog.serves(&forged, &postgres), "another digest");
    }

    #[test]
    fn a_bare_name_provides_what_its_newest_version_provides() {
        let boot = BootEnvironments::new([], None);
        let mut newest = version("p.web", "2", 'e');
        newest.body = newest.body.replace(r#"["rust"]"#, r#"["node","rust"]"#);
        let catalog = Catalog::new(&boot, vec![newest, version("p.web", "1", 'd')]);
        assert_eq!(catalog.provides("p.web"), ["node", "rust"]);
        assert_eq!(catalog.provides("p.web@1"), ["rust"]);
    }
}
