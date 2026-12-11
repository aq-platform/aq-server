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

pub const ANTIGRAVITY_VERSION: &str = "1.5.25";
pub const ANTIGRAVITY_ADAPTER: &str = "aq.antigravity-docker-result-local-adapter";
pub const ANTIGRAVITY_ARCHIVE_URL: &str = "https://storage.googleapis.com/antigravity-public/antigravity-cli/1.5.25-4542227695927296/linux-x64/cli_linux_x64.tar.gz";
pub const ANTIGRAVITY_ARCHIVE_SHA256: &str =
    "1b46028b579c9e14ddff352caa5d921a4e9c6bd81cdfa936ab4c48ec5c217210";
pub const ANTIGRAVITY_ARCHIVE_MEMBER: &str = "antigravity";
pub const ANTIGRAVITY_BINARY_SHA256: &str =
    "f3eb9b40b736feb411c086e41f2bb314af91470c60d4fe1973125482f983e449";
pub const ANTIGRAVITY_INSTALL_PATH: &str = "/opt/aq/harnesses/antigravity/agy";

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum AntigravityError {
    #[error("antigravity_version_unqualified")]
    Version,
    #[error("antigravity_adapter_unqualified")]
    Adapter,
    #[error("antigravity_confinement_unqualified")]
    Confinement,
    #[error("antigravity_model_unqualified")]
    Model,
    #[error("antigravity_route_unqualified")]
    Route,
}
pub fn validate_antigravity(h: &InstalledHarness) -> Result<(), AntigravityError> {
    if h.cli_version != ANTIGRAVITY_VERSION {
        return Err(AntigravityError::Version);
    }
    if h.adapter.id.as_str() != ANTIGRAVITY_ADAPTER {
        return Err(AntigravityError::Adapter);
    }
    if !h
        .capabilities
        .iter()
        .any(|c| c.id.as_str() == "aq.harness.container-confinement" && c.version == 1)
        || h.capabilities
            .iter()
            .any(|c| c.id.as_str() == "aq.harness.confined-worktree")
    {
        return Err(AntigravityError::Confinement);
    }
    Ok(())
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AntigravityRoute {
    Subscription,
    GeminiApiProxy,
}
impl AntigravityRoute {
    pub fn resolve(provider: &str, kind: CredentialKind) -> Result<Self, AntigravityError> {
        match (provider, kind) {
            ("google", CredentialKind::SubscriptionLogin) => Ok(Self::Subscription),
            ("google", CredentialKind::ApiKey) => Ok(Self::GeminiApiProxy),
            _ => Err(AntigravityError::Route),
        }
    }
}
pub fn validate_antigravity_model(model: &str) -> Result<(), AntigravityError> {
    if ANTIGRAVITY_MODELS.contains(&model) {
        Ok(())
    } else {
        Err(AntigravityError::Model)
    }
}
pub const ANTIGRAVITY_MODELS: [&str; 25] = [
    "gemini-4-neon-high",
    "gemini-4-neon-xhigh",
    "gemini-4-neon-medium",
    "gemini-4-neon-low",
    "gemini-4-carbon-high",
    "gemini-4-carbon-medium",
    "gemini-4-carbon-low",
    "gemini-4-hydrogen-high",
    "gemini-4-hydrogen-xhigh",
    "gemini-4-hydrogen-medium",
    "gemini-4-hydrogen-low",
    "gemini-4-argon-high",
    "gemini-4-argon-medium",
    "gemini-4-argon-low",
    "gemini-3.8-flash-high",
    "gemini-3.8-flash-medium",
    "gemini-3.8-flash-low",
    "gemini-3.7-flash-high",
    "gemini-3.7-flash-medium",
    "gemini-3.7-flash-low",
    "gemini-3.6-flash-high",
    "gemini-3.6-flash-medium",
    "gemini-3.6-flash-low",
    "gemini-3.1-pro-high",
    "gemini-3.1-pro-low",
];
