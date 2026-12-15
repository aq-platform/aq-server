//! Dashboard registration. The caller supplies names and existing profile IDs.
//! Only the service chooses the workspace, repository and publication scopes.
use super::{CreateRequest, GithubRepository, PublicationRequest, Transport, derived, label, slug};
use crate::PublicationMode;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

pub use super::app::PROFILE as APP;

#[derive(Deserialize, Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Create,
    Existing,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Registration {
    pub operation_id: Uuid,
    pub mode: Mode,
    pub name: String,
    pub github: GithubRepository,
    pub default_role: String,
    pub default_intelligence: String,
    pub environment: String,
    pub credential_profile: String,
}

#[derive(Serialize)]
pub struct Options {
    pub owners: Vec<String>,
    pub profiles: Vec<String>,
    pub roles: Vec<String>,
    pub levels: Vec<String>,
    pub environments: Vec<String>,
    pub unavailable: Option<&'static str>,
    pub app_creation: bool,
}

impl Registration {
    pub fn validate(&self, choices: &Options) -> Result<(), &'static str> {
        if let Some(reason) = choices.unavailable {
            return Err(reason);
        }
        if self.operation_id.is_nil()
            || self.name.trim().is_empty()
            || self.name.len() > 128
            || self.name.trim() != self.name
            || self.name.chars().any(char::is_control)
        {
            return Err("Choose a project name of 1 to 128 bytes.");
        }
        if !slug(&self.github.owner)
            || !slug(&self.github.name)
            || self.github.name.ends_with(".git")
            || !choices
                .owners
                .iter()
                .any(|owner| owner.eq_ignore_ascii_case(&self.github.owner))
        {
            return Err(
                "Choose a configured GitHub owner and enter the repository name without a URL or .git suffix.",
            );
        }
        if !label(&self.credential_profile) || !choices.profiles.contains(&self.credential_profile)
        {
            return Err("Choose a configured GitHub connection.");
        }
        if self.mode == Mode::Create && self.credential_profile == APP && !choices.app_creation {
            return Err(
                "Configure the GitHub repository creator or choose an existing repository.",
            );
        }
        if !choices.roles.contains(&self.default_role)
            || !choices.levels.contains(&self.default_intelligence)
            || !choices.environments.contains(&self.environment)
        {
            return Err("Choose an available role, intelligence level and environment.");
        }
        Ok(())
    }

    pub async fn duplicate(&self, pool: &PgPool) -> sqlx::Result<bool> {
        sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM project_execution_bindings b
                LEFT JOIN repository_onboardings o ON o.project_id=b.project_id AND o.step='bound'
                WHERE to_jsonb(b)->>'deleted' IS NULL AND b.project_id<>$1
                AND (lower(b.binding->>'name')=lower($2) OR
                    (lower(o.state#>>'{request,github,owner}')=lower($3)
                     AND lower(o.state#>>'{request,github,name}')=lower($4))))",
        )
        .bind(derived(self.operation_id, "project"))
        .bind(&self.name)
        .bind(&self.github.owner)
        .bind(&self.github.name)
        .fetch_one(pool)
        .await
    }

    pub fn workspace(&self) -> Uuid {
        derived(self.operation_id, "workspace")
    }

    pub fn request(self) -> CreateRequest {
        let op = self.operation_id;
        let project = derived(op, "project");
        let repository = derived(op, "repository");
        let ceilings = ceilings_v1(project, repository);
        let digest = digest(&ceilings);
        let template = json!({
            "schema_version":1,"enabled":true,"graph_adapter_reference":"aq.graph.configured",
            "graph_workspace_id":self.workspace(),"allowed_node_ids":[],"allowed_worker_groups":[],
            "allow_enrolled_nodes":true,"allowed_environments":[self.environment],
            "default_role":self.default_role,"default_intelligence":self.default_intelligence,
            "policy":{"identity":format!("aq.project:{project}"),"revision":"1","digest":digest},
            "context":[],"ceilings":ceilings
        });
        CreateRequest {
            operation_id: op,
            name: self.name,
            github: self.github,
            private: true,
            default_branch: None,
            transport: Transport::Https,
            credential_profile: Some(self.credential_profile),
            creation_credential_profile: None,
            publication: PublicationRequest {
                mode: PublicationMode::PullRequest,
                wait_for_checks: None,
            },
            template: template.as_object().expect("fixed object").clone(),
        }
    }
}

fn digest(value: &serde_json::Value) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(value.to_string()))
}

/// The public policy definition for dashboard registration v1. Its compact
/// sorted JSON was already pinned by the first version of the dashboard.
/// Preserve these bytes for existing bindings even when new defaults evolve.
pub fn ceilings_v1(project: Uuid, repository: Uuid) -> serde_json::Value {
    let mut ceilings = json!({
        "permissions":[
            {"operation":"task.read","scope_reference":format!("project:{project}")},
            {"operation":"knowledge.read","scope_reference":format!("project:{project}")},
            {"operation":"source.write","scope_reference":format!("repository:{repository}")}
        ],
        "context_bytes":65536,"wall_time_ms":14400000,"memory_bytes":6442450944_u64,
        "cpu_millis":2000,"process_limit":512,"cost_limit_microunits":null,"currency":null,
        "require_hard_cost_enforcement":false
    });

    ceilings.sort_all_objects();
    ceilings
}

/// Resolve only the validation policy pinned by this dashboard binding.
/// A user-provided reference or even a matching digest for other ceilings
/// cannot turn arbitrary project data into a public definition.
pub fn validation_body(
    project: Uuid,
    repository: Uuid,
    reference: &aq_admission::ArtifactRef,
    ceilings: &impl Serialize,
) -> Option<String> {
    if reference.id.as_str() != format!("aq.project:{project}") || reference.version.as_str() != "1"
    {
        return None;
    }
    let expected = ceilings_v1(project, repository);
    if serde_json::to_value(ceilings).ok()? != expected
        || reference.digest.as_str() != digest(&expected)
    {
        return None;
    }
    Some(expected.to_string())
}
