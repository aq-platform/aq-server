//! Server qualification for the OpenCode CLI adapter (0005 §8.3).
use crate::{CredentialKind, InstalledHarness};
use serde::{Deserialize, Serialize};

pub const OPENCODE_VERSION: &str = "1.18.35";
pub const OPENCODE_ADAPTER: &str = "aq.opencode-result-local-adapter";

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum HarnessCatalogError {
    #[error("opencode_version_unqualified")]
    VersionUnqualified,
    #[error("opencode_adapter_unqualified")]
    AdapterUnqualified,
    #[error("container_confinement_not_advertised")]
    ContainerNotAdvertised,
    #[error("opencode_route_unqualified")]
    RouteUnqualified,
}

/// Unknown versions are never inferred compatible with the qualified pin.
pub fn validate_opencode(harness: &InstalledHarness) -> Result<(), HarnessCatalogError> {
    if harness.cli_version != OPENCODE_VERSION {
        return Err(HarnessCatalogError::VersionUnqualified);
    }
    if harness.adapter.id.as_str() != OPENCODE_ADAPTER {
        return Err(HarnessCatalogError::AdapterUnqualified);
    }
    if !harness
        .capabilities
        .iter()
        .any(|c| c.id.as_str() == "aq.harness.container-confinement" && c.version == 1)
    {
        return Err(HarnessCatalogError::ContainerNotAdvertised);
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OpenCodeRoute {
    Subscription,
    ResponsesProxy,
    Ollama,
}
impl OpenCodeRoute {
    pub fn provider(self) -> &'static str {
        match self {
            Self::Subscription | Self::ResponsesProxy => "openai",
            Self::Ollama => "ollama",
        }
    }
    /// Credential kind selects the OpenAI route; Ollama uses its local endpoint.
    pub fn resolve(provider: &str, kind: CredentialKind) -> Result<Self, HarnessCatalogError> {
        match (provider, kind) {
            ("openai", CredentialKind::SubscriptionLogin) => Ok(Self::Subscription),
            ("openai", CredentialKind::ApiKey) => Ok(Self::ResponsesProxy),
            ("ollama", CredentialKind::ApiKey) => Ok(Self::Ollama),
            _ => Err(HarnessCatalogError::RouteUnqualified),
        }
    }
}
