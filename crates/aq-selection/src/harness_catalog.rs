//! Server qualification for the OpenCode (0005 §8.3) and Antigravity CLI
//! adapters. CLI versions, adapter ids, bundle pins, the Antigravity model list,
//! required capabilities and the provider routes all come from the vendored
//! aq-worker harness catalog (spec 0022 §1); `build.rs` generates the constants
//! below from it, so none of them is written in this crate.
use crate::{CredentialKind, InstalledHarness};
use aq_harness_catalog::{Harness, Transport};
use serde::{Deserialize, Serialize};

include!(concat!(env!("OUT_DIR"), "/harness_catalog_pins.rs"));

/// The catalog entry of `name`, one of the catalog harnesses `build.rs` read.
fn entry(name: &str) -> &'static Harness {
    (aq_harness_catalog::catalog().harness(name)).expect("vendored catalog harness")
}
/// Whether `harness` advertises every capability its catalog entry requires.
fn advertises_required(name: &str, harness: &InstalledHarness) -> bool {
    entry(name).required_capabilities.iter().all(|required| {
        (harness.capabilities.iter())
            .any(|c| c.id.as_str() == required.id && c.version == required.version)
    })
}
/// The catalog route `harness` uses for `provider` with a server
/// credential of `kind`. A catalog `api_key` route, and the credential-free
/// (`none`) local endpoint route, is an API-key credential on the server;
/// every other catalog credential kind is a subscription login.
fn catalog_route(
    harness: &str,
    provider: &str,
    kind: CredentialKind,
) -> Option<&'static aq_harness_catalog::Route> {
    let server_kind = |catalog_kind: &str| match catalog_kind {
        "api_key" | "none" => CredentialKind::ApiKey,
        _ => CredentialKind::SubscriptionLogin,
    };
    (entry(harness).routes.iter())
        .find(|r| r.provider == provider && server_kind(&r.credential_kind) == kind)
}
/// The provider of the catalog route of `harness` that uses `transport`.
fn route_provider(harness: &str, transport: Transport) -> &'static str {
    (entry(harness).routes.iter())
        .find(|r| r.transport == transport)
        .map(|r| r.provider.as_str())
        .expect("vendored catalog route")
}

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

/// Version drift is advisory. Selection checks archive identity and model support separately.
pub(crate) fn concrete_release(harness: &str, reported: &str, expected: &str) -> bool {
    if reported == expected {
        return true;
    }
    let mut parts = reported.split('.');
    if parts.clone().count() != 3
        || !parts.all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
    {
        return false;
    }
    tracing::warn!(
        harness,
        reported,
        expected,
        "CLI release differs from catalog"
    );
    true
}

pub fn validate_opencode(harness: &InstalledHarness) -> Result<(), HarnessCatalogError> {
    if !concrete_release("opencode", &harness.cli_version, OPENCODE_VERSION) {
        return Err(HarnessCatalogError::VersionUnqualified);
    }
    if harness.adapter.id.as_str() != OPENCODE_ADAPTER {
        return Err(HarnessCatalogError::AdapterUnqualified);
    }
    if !advertises_required("opencode", harness) {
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
            Self::Subscription | Self::ResponsesProxy => {
                route_provider("opencode", Transport::OpenaiSubscription)
            }
            Self::Ollama => route_provider("opencode", Transport::LocalOpenaiCompatible),
        }
    }
    /// Credential kind selects the OpenAI route; Ollama uses its local endpoint.
    /// The catalog routes come first. The Responses proxy, the server's route
    /// for an API key of the subscription route's provider, has no catalog row.
    pub fn resolve(provider: &str, kind: CredentialKind) -> Result<Self, HarnessCatalogError> {
        match catalog_route("opencode", provider, kind).map(|r| r.transport) {
            Some(Transport::OpenaiSubscription) => Ok(Self::Subscription),
            Some(Transport::LocalOpenaiCompatible) => Ok(Self::Ollama),
            None if kind == CredentialKind::ApiKey
                && provider == Self::ResponsesProxy.provider() =>
            {
                Ok(Self::ResponsesProxy)
            }
            _ => Err(HarnessCatalogError::RouteUnqualified),
        }
    }
}

/// Where the worker installs the Antigravity bundle; not a catalog field.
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
    if !concrete_release("antigravity", &h.cli_version, ANTIGRAVITY_VERSION) {
        return Err(AntigravityError::Version);
    }
    if h.adapter.id.as_str() != ANTIGRAVITY_ADAPTER {
        return Err(AntigravityError::Adapter);
    }
    if !advertises_required("antigravity", h)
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
    fn catalog_route(
        provider: &str,
        kind: CredentialKind,
    ) -> Result<(Self, &'static aq_harness_catalog::Route), AntigravityError> {
        let route = catalog_route("antigravity", provider, kind).ok_or(AntigravityError::Route)?;
        let transport = match route.transport {
            Transport::GoogleLoginEgress => Self::Subscription,
            Transport::GeminiApiProxy => Self::GeminiApiProxy,
            _ => return Err(AntigravityError::Route),
        };
        Ok((transport, route))
    }

    pub fn resolve(provider: &str, kind: CredentialKind) -> Result<Self, AntigravityError> {
        Self::catalog_route(provider, kind).map(|(transport, _)| transport)
    }
}
pub fn validate_antigravity_model(model: &str) -> Result<(), AntigravityError> {
    if aq_profiles::roles::model_allowed("antigravity", model) {
        Ok(())
    } else {
        Err(AntigravityError::Model)
    }
}
/// Node inventory advertises a union. Only the selected credential's route can run the model.
pub fn validate_antigravity_model_on_route(
    provider: &str,
    kind: CredentialKind,
    model: &str,
) -> Result<(), AntigravityError> {
    let (_, route) = AntigravityRoute::catalog_route(provider, kind)?;
    let harness = entry("antigravity");
    if harness.supports_model_on_route(ANTIGRAVITY_VERSION, provider, &route.credential_kind, model)
    {
        validate_antigravity_model(model)
    } else {
        Err(AntigravityError::Model)
    }
}
/// Public route qualification bytes. This qualifies transport only; the
/// owner's harness entry still pins the unchanged adapter and environment.
pub const OPENCODE_OLLAMA: &str = "opencode-ollama";
pub const OPENCODE_OLLAMA_BODY: &str =
    r#"{"harness":"opencode","provider":"ollama","cli_version":"1.18.35","credentials":[]}"#;
pub const OPENCODE_MAGNITUDE: &str = "opencode-magnitude";
pub const OPENCODE_MAGNITUDE_BODY: &str =
    r#"{"harness":"opencode","provider":"magnitude","cli_version":"1.18.35","credentials":[]}"#;
fn local_qualification(id: &str, body: &str) -> crate::ArtifactRef {
    crate::ArtifactRef {
        id: crate::Text::new(id).expect("static id"),
        version: crate::Text::new("1").expect("static version"),
        digest: crate::Digest::of(body.as_bytes()),
    }
}
pub fn opencode_ollama_qualification() -> crate::ArtifactRef {
    local_qualification(OPENCODE_OLLAMA, OPENCODE_OLLAMA_BODY)
}
pub fn opencode_magnitude_qualification() -> crate::ArtifactRef {
    local_qualification(OPENCODE_MAGNITUDE, OPENCODE_MAGNITUDE_BODY)
}

/// Unknown keys and non-exact references fail closed, including digest drift.
pub fn resolve_template_qualifications(
    entries: &std::collections::BTreeMap<String, crate::ArtifactRef>,
) -> Result<(), HarnessCatalogError> {
    if entries.iter().all(|(key, reference)| match key.as_str() {
        OPENCODE_OLLAMA => *reference == opencode_ollama_qualification(),
        OPENCODE_MAGNITUDE => {
            entries.contains_key(OPENCODE_OLLAMA)
                && *reference == opencode_magnitude_qualification()
        }
        _ => false,
    }) {
        Ok(())
    } else {
        Err(HarnessCatalogError::RouteUnqualified)
    }
}

pub(crate) fn advertises_ollama(harness: &InstalledHarness) -> bool {
    harness.template_harness_qualifications.get(OPENCODE_OLLAMA)
        == Some(&opencode_ollama_qualification())
}

/// An Ollama tag with a reserved name is never evidence of a Magnitude
/// endpoint. Require the engine qualification on the same worker snapshot.
fn qualified_magnitude(harness: &InstalledHarness, model: &str) -> bool {
    aq_profiles::roles::magnitude::valid(model)
        && harness
            .template_harness_qualifications
            .get(OPENCODE_MAGNITUDE)
            == Some(&opencode_magnitude_qualification())
}

/// Apply the same local routing rules to suggestions as to placement.
pub fn opencode_local_models(mut harness: InstalledHarness) -> Vec<String> {
    if harness.harness != "opencode" || !advertises_ollama(&harness) {
        return Vec::new();
    }
    let mut models = std::mem::take(&mut harness.ollama_models);
    models.retain(|model| {
        !aq_profiles::roles::magnitude::reserved(model) || qualified_magnitude(&harness, model)
    });
    models
}

pub fn check_opencode_provider(
    harness: &InstalledHarness,
    provider: &str,
    model: &str,
) -> Result<(), &'static str> {
    let ollama = advertises_ollama(harness);
    if aq_profiles::roles::magnitude::reserved(model) {
        return if provider == "ollama"
            && ollama
            && qualified_magnitude(harness, model)
            && harness.ollama_models.iter().any(|m| m == model)
        {
            Ok(())
        } else {
            Err("node_does_not_advertise_magnitude_model")
        };
    }
    match provider {
        "ollama" if !ollama => Err("node_does_not_advertise_opencode_on_ollama"),
        "ollama" if !harness.ollama_models.iter().any(|m| m == model) => {
            Err("node_does_not_advertise_ollama_model")
        }
        "ollama" => Ok(()),
        "openai" if ollama => Err("node_does_not_advertise_opencode_on_openai"),
        "openai" => Ok(()),
        _ => Err("opencode_route_unqualified"),
    }
}

/// Facts copied from a fresh authenticated report of this runtime’s machine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BundleInventory {
    pub installed: bool,
    pub version: String,
    pub bundle_digest: Option<String>,
    pub runnable_models: Option<Vec<String>>,
    pub unsupported_models: Option<Vec<String>>,
}

/// Catalog sandbox adapters need a verified installed bundle. Old inventory can
/// run models without a known floor, but never establishes support for a floor.
pub fn check_model(harness: &InstalledHarness, model: &str) -> Result<(), &'static str> {
    let Some(catalog) = aq_harness_catalog::catalog().harness(&harness.harness) else {
        return Ok(());
    };
    if !catalog.supports_model(&harness.cli_version, model)
        || (harness.harness == "antigravity" && validate_antigravity_model(model).is_err())
    {
        return Err("harness_model_unsupported");
    }
    if catalog.adapter_id != harness.adapter.id.as_str() && harness.bundle.is_none() {
        return if catalog
            .model_constraints
            .minimum_cli_versions
            .contains_key(model)
        {
            Err("harness_model_capability_unknown")
        } else {
            Ok(())
        };
    }
    let bundle = harness
        .bundle
        .as_ref()
        .ok_or("harness_bundle_unavailable")?;
    if !bundle.installed
        || bundle.bundle_digest.as_deref() != Some(catalog.bundle.archive_sha256.as_str())
    {
        return Err("harness_bundle_unavailable");
    }
    // The authenticated inventory and catalog identify the same immutable archive.
    // A different label cannot grant a capability absent from the verified build.
    if bundle.version != harness.cli_version || bundle.version != catalog.cli_version {
        tracing::warn!(cli = %harness.harness, reported = ?bundle.version,
            configured = ?harness.cli_version, catalog = %catalog.cli_version,
            "Harness version labels differ for the same verified archive");
        if !catalog.supports_model(&catalog.cli_version, model)
            || !catalog.supports_model(&bundle.version, model)
        {
            return Err("harness_model_unsupported");
        }
    }
    if bundle
        .unsupported_models
        .as_ref()
        .is_some_and(|v| v.iter().any(|m| m == model))
        || bundle
            .runnable_models
            .as_ref()
            .is_some_and(|v| !v.iter().any(|m| m == model))
    {
        return Err("harness_model_unsupported");
    }
    if catalog
        .model_constraints
        .minimum_cli_versions
        .contains_key(model)
        && bundle.runnable_models.is_none()
        && bundle.unsupported_models.is_none()
    {
        return Err("harness_model_capability_unknown");
    }
    Ok(())
}
