//! Daemon-owned admission policy. Paths, URLs and arbitrary executable hooks are
//! deliberately absent; actual Git/Graph/credential adapters come from Config.
use aq_admission::{ArtifactRef, SourceSelection, transport::Feature};
use aq_selection::DeliveryCapability;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use uuid::Uuid;

pub(crate) mod effective;

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct QualifiedRuntime {
    pub runtime: ArtifactRef,
    pub qualification: ArtifactRef,
    pub capabilities: Vec<aq_session_protocol::Capability>,
    pub features: Vec<Feature>,
    pub material_delivery: Option<DeliveryCapability>,
    /// Backend attested by the daemon operator for this exact runtime qualification.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend_kind: Option<aq_selection::BackendKind>,
}
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectPolicy {
    pub project_id: Uuid,
    pub enabled: bool,
    pub priority: i32,
    pub source: SourceSelection,
    pub retention_handle: Uuid,
    /// C4 placement preference/capability override; absent uses the default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placement: Option<super::placement::PlacementPolicy>,
    /// Agent grant ceilings, owner additions and draft authority by work kind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_grants: Option<aq_agent_grants::resolve::ProjectGrants>,
}
impl ProjectPolicy {
    pub(crate) fn validate(&self) -> Result<(), String> {
        if self.project_id.is_nil()
            || self.retention_handle.is_nil()
            || !(-1_000_000..=1_000_000).contains(&self.priority)
        {
            return Err("project source policy bounds".into());
        }
        self.source
            .validate()
            .map_err(|_| "explicit immutable object or safe source ref required")?;
        if let Some(grants) = &self.agent_grants {
            grants.validate().map_err(|e| e.to_string())?;
        }
        if let Some(placement) = &self.placement {
            placement.validate()?;
        }
        Ok(())
    }

    #[cfg(feature = "research_loops")]
    fn stored_record(&self, revision: u64) -> Result<ProjectPolicyRecord, String> {
        let anchor = aq_selection::digest(&("aq.stored-project-execution/v1", self))
            .map_err(|_| "stored project policy digest")?;
        Ok(self.record(revision, anchor))
    }

    /// The retained source-policy record for this project at one configuration.
    pub(crate) fn record(
        &self,
        revision: u64,
        configuration_digest: aq_admission::Digest,
    ) -> ProjectPolicyRecord {
        ProjectPolicyRecord {
            schema_version: 1,
            project_id: self.project_id,
            revision,
            configuration_digest,
            enabled: self.enabled,
            priority: self.priority,
            source: self.source.clone(),
            retention_handle: self.retention_handle,
        }
    }
}
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProfiledConfig {
    pub revision: u64,
    pub qualified_runtimes: Vec<QualifiedRuntime>,
    pub projects: Vec<ProjectPolicy>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub definition_bodies: Vec<super::definitions::Definition>,
}
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectPolicyRecord {
    pub schema_version: u32,
    pub project_id: Uuid,
    pub revision: u64,
    pub configuration_digest: aq_admission::Digest,
    pub enabled: bool,
    pub priority: i32,
    pub source: SourceSelection,
    pub retention_handle: Uuid,
}
impl ProjectPolicyRecord {
    pub fn artifact(&self) -> Result<ArtifactRef, String> {
        if self.schema_version != 1
            || self.project_id.is_nil()
            || self.revision == 0
            || self.revision > i64::MAX as u64
        {
            return Err("project policy record identity".into());
        }
        Ok(ArtifactRef {
            id: aq_admission::Text::new(format!("aq.project-source-policy/{}", self.project_id))
                .map_err(|_| "policy artifact identity")?,
            version: aq_admission::Text::new(self.revision.to_string())
                .map_err(|_| "policy artifact version")?,
            digest: aq_selection::digest(self).map_err(|_| "policy artifact encoding")?,
        })
    }
}
fn artifact(value: &ArtifactRef) -> Result<(), String> {
    use aq_session_protocol::Validate;
    value
        .id
        .validate()
        .map_err(|_| "invalid configured artifact identity")?;
    value
        .version
        .validate()
        .map_err(|_| "invalid configured artifact version")?;
    if value.id.as_str().len() > 512 || value.version.as_str().len() > 512 {
        return Err("configured artifact bound".into());
    }
    Ok(())
}
impl ProfiledConfig {
    pub fn enabled_projects(&self) -> Vec<uuid::Uuid> {
        (self.projects.iter().filter(|p| p.enabled))
            .map(|p| p.project_id)
            .collect()
    }
    pub fn validate(&self) -> Result<(), String> {
        super::definitions::validate_catalog(&self.definition_bodies)?;
        super::accepted_preparation::policy::validate_catalog(self)?;
        super::accepted_refresh::policy::validate_catalog(self)?;
        super::phase_execution::policy::validate_catalog(self)?;
        super::phase_refresh_execution::policy::validate_catalog(self)?;
        super::phase_terminal::qualification::validate_catalog(self)?;
        super::phase_refresh_terminal::qualification::validate_catalog(self)?;
        if self.revision == 0
            || self.revision > i64::MAX as u64
            || self.qualified_runtimes.len() > 32
            || self.projects.len() > aq_role_settings::MAX_PROFILED_PROJECTS as usize
        {
            return Err("profiled policy bounds".into());
        }
        validate_runtimes(&self.qualified_runtimes)?;
        validate_projects(&self.projects)?;
        Ok(())
    }
    /// Compact authority anchor. Private immutable Definition construction proves
    /// each reference digest equals its body, so request paths never rehash MiBs.
    /// Input/output serde still retains complete bodies for exact roundtrips.
    /// Stored overrides use a project-local anchor and never enter this digest.
    pub fn configuration_digest(&self) -> Result<aq_admission::Digest, String> {
        #[derive(Serialize)]
        struct Anchor<'a> {
            revision: u64,
            qualified_runtimes: &'a [QualifiedRuntime],
            projects: &'a [ProjectPolicy],
            #[serde(skip_serializing_if = "Vec::is_empty")]
            definition_bodies: Vec<super::definitions::DefinitionReference<'a>>,
        }
        aq_selection::digest(&Anchor {
            revision: self.revision,
            qualified_runtimes: &self.qualified_runtimes,
            projects: &self.projects,
            definition_bodies: super::definitions::references(&self.definition_bodies),
        })
        .map_err(|_| "profiled configuration digest".into())
    }
    pub fn project_policy_record(&self, project_id: Uuid) -> Result<ProjectPolicyRecord, String> {
        self.validate()?;
        let policy = self
            .projects
            .iter()
            .find(|policy| policy.project_id == project_id)
            .ok_or("project has no configured source policy")?;
        Ok(policy.record(self.revision, self.configuration_digest()?))
    }
    pub fn project_policy_ref(&self, project_id: Uuid) -> Result<ArtifactRef, String> {
        self.project_policy_record(project_id)?.artifact()
    }
    pub fn qualified(
        &self,
        request: &aq_admission::transport::Register,
    ) -> Result<&QualifiedRuntime, String> {
        self.validate()?;
        aq_admission::transport::TransportDocument::Register(request.clone())
            .validate()
            .map_err(|_| "invalid runtime registration")?;
        let runtime = self
            .qualified_runtimes
            .iter()
            .find(|runtime| runtime.runtime == request.runtime)
            .ok_or("runtime has no exact daemon-owned qualification")?;
        aq_session_protocol::require_capabilities(&runtime.capabilities, &request.capabilities)
            .map_err(|_| "qualified runtime capability mismatch")?;
        if !same_features(&request.features, &runtime.features) {
            return Err("qualified runtime feature mismatch".into());
        }
        Ok(runtime)
    }
}
/// Both feature lists contain exactly the same features.
fn same_features(requested: &[Feature], qualified: &[Feature]) -> bool {
    requested.iter().all(|feature| qualified.contains(feature))
        && qualified.iter().all(|feature| requested.contains(feature))
}
pub fn deserialize<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<std::sync::Arc<ProfiledConfig>>, D::Error> {
    Option::<ProfiledConfig>::deserialize(deserializer)?
        .map(|config| {
            config.validate().map_err(serde::de::Error::custom)?;
            Ok(std::sync::Arc::new(config))
        })
        .transpose()
}

fn validate_runtimes(items: &[QualifiedRuntime]) -> Result<(), String> {
    let mut runtimes = BTreeSet::new();
    for item in items {
        artifact(&item.runtime)?;
        artifact(&item.qualification)?;
        if !runtimes.insert((item.runtime.id.clone(), item.runtime.version.clone()))
            || item.features.len() > 4
            || item.features.iter().collect::<BTreeSet<_>>().len() != item.features.len()
        {
            return Err("duplicate or unbounded qualified runtime".into());
        }
        aq_session_protocol::require_capabilities(&item.capabilities, &item.capabilities)
            .map_err(|_| "invalid qualified runtime capabilities")?;
        validate_material_delivery(item)?;
    }
    Ok(())
}

/// Configured material delivery is version 1 and requires server material.
fn validate_material_delivery(item: &QualifiedRuntime) -> Result<(), String> {
    let Some(delivery) = &item.material_delivery else {
        return Ok(());
    };
    artifact(&delivery.adapter)?;
    if delivery.version != 1 || !item.features.contains(&Feature::ServerMaterialV1) {
        return Err("unsupported configured material delivery".into());
    }
    Ok(())
}

fn validate_projects(items: &[ProjectPolicy]) -> Result<(), String> {
    let mut projects = BTreeSet::new();
    for project in items {
        if !projects.insert(project.project_id) {
            return Err("project source policy bounds".into());
        }
        project.validate()?;
    }
    Ok(())
}
