//! Private-file observation for a prospective preparation lease. The caller
//! must fence current registry/assignment/configuration after this external I/O.
use super::{HeadSource, LoadedRegistry, MaterialError, ProtectedMaterial, source_or_configured};
use aq_admission::{Digest, Label, LaunchBinding, MaterialLease, SessionIdentity};
use aq_selection::harness_catalog::OpenCodeRoute;
use aq_selection::{ExecutionTarget, ResolvedSelection};
use uuid::Uuid;

pub fn issue_for_selection(
    registry: &LoadedRegistry,
    selection: &ResolvedSelection,
    binding: &LaunchBinding,
    lease_id: Uuid,
    issued_at_ms: u64,
    expires_at_ms: u64,
    backend_kind: Option<aq_selection::BackendKind>,
) -> Result<MaterialLease, MaterialError> {
    issue_for_selection_from(
        registry,
        selection,
        binding,
        lease_id,
        issued_at_ms,
        expires_at_ms,
        backend_kind,
        None,
    )
}
/// Issues from the newest subscription-login lineage revision when `head` is
/// given (looked up by the caller before this blocking read).
#[allow(clippy::too_many_arguments)]
pub fn issue_for_selection_from(
    registry: &LoadedRegistry,
    selection: &ResolvedSelection,
    binding: &LaunchBinding,
    lease_id: Uuid,
    issued_at_ms: u64,
    expires_at_ms: u64,
    backend_kind: Option<aq_selection::BackendKind>,
    head: Option<&HeadSource>,
) -> Result<MaterialLease, MaterialError> {
    let ExecutionTarget::Worker { node_id, boot_id } = selection.target else {
        return Err(MaterialError::Scope);
    };
    if !matches!(binding.session,SessionIdentity::Remote {node_id:assigned,boot_id:boot,..} if assigned==node_id && boot==boot_id)
    {
        return Err(MaterialError::Scope);
    }
    let (index, credential) = credential_for_selection(registry, selection, node_id, backend_kind)?;
    let opencode_route = if selection.choice.harness == "opencode" {
        Some(
            OpenCodeRoute::resolve(&credential.provider, credential.kind)
                .map_err(|_| MaterialError::Scope)?,
        )
    } else {
        None
    };
    let material = lease_bytes(registry, index, head)?;
    if let Some(route) = opencode_route {
        validate_opencode_material(
            route,
            registry.config.material_store.is_some(),
            material.bytes(),
        )?;
    }
    if selection.choice.harness == "antigravity"
        && credential.kind == aq_selection::CredentialKind::SubscriptionLogin
        && (registry.config.material_store.is_none()
            || !crate::antigravity::valid(material.bytes()))
    {
        return Err(MaterialError::Scope);
    }
    let lease = MaterialLease {
        schema_version: 1,
        lease_id,
        binding: binding.clone(),
        credential_profile: credential.profile.clone(),
        credential_revision: credential.revision,
        provider: Label::new(&credential.provider).map_err(|_| MaterialError::Scope)?,
        account_reference: Label::new(&credential.account_reference)
            .map_err(|_| MaterialError::Scope)?,
        endpoint_reference: Label::new(&credential.endpoint_reference)
            .map_err(|_| MaterialError::Scope)?,
        purpose: Label::new(purpose(&selection.choice)).map_err(|_| MaterialError::Scope)?,
        material_digest: Digest::of(material.bytes()),
        material_bytes: material.bytes().len() as u64,
        issued_at_ms,
        expires_at_ms,
    };
    lease.validate().map_err(|_| MaterialError::Scope)?;
    Ok(lease)
}

fn credential_for_selection<'a>(
    registry: &'a LoadedRegistry,
    selection: &ResolvedSelection,
    node_id: Uuid,
    backend_kind: Option<aq_selection::BackendKind>,
) -> Result<(usize, &'a aq_selection::AuthorizedCredential), MaterialError> {
    let (index, credential) = registry
        .credentials
        .iter()
        .enumerate()
        .find(|(_, c)| {
            c.profile == selection.choice.credential_profile
                && c.revision == selection.credential_revision
        })
        .ok_or(MaterialError::Scope)?;
    let configured = registry
        .config
        .credentials
        .get(index)
        .ok_or(MaterialError::Unavailable)?;
    if selection.choice.harness == "antigravity" {
        aq_selection::harness_catalog::AntigravityRoute::resolve(
            &credential.provider,
            configured.kind,
        )
        .map_err(|_| MaterialError::Scope)?;
    }
    if !credential.enabled
        || !credential.provisionable
        || credential.material_owner.is_none()
        || !configured.prepares_material()
        || configured.ollama_endpoint() != selection.choice.is_local_ollama()
        || !configured.allows(node_id)
        || aq_selection::credential_backend_policy(&configured.allowed_backends, backend_kind)
            .is_err()
        || credential.provider != selection.choice.provider
        || credential.account_reference != selection.choice.account_reference
        || credential.endpoint_reference != selection.choice.endpoint_reference
    {
        return Err(MaterialError::Scope);
    }
    Ok((index, credential))
}

pub fn purpose(choice: &aq_selection::ConcreteChoice) -> &'static str {
    if choice.is_local_ollama() {
        aq_admission::LOCAL_ENDPOINT_PURPOSE
    } else {
        "model-authentication"
    }
}

/// Only a provider-record endpoint can request the constant empty store.
/// Never consult files or a login lineage for this route.
pub fn lease_bytes(
    registry: &LoadedRegistry,
    index: usize,
    head: Option<&HeadSource>,
) -> Result<ProtectedMaterial, MaterialError> {
    let config = registry
        .config
        .credentials
        .get(index)
        .ok_or(MaterialError::Scope)?;
    if config.ollama_endpoint() {
        if head.is_some() {
            return Err(MaterialError::Scope);
        }
        return Ok(ProtectedMaterial::owned(zeroize::Zeroizing::new(
            aq_admission::EMPTY_OPENCODE_STORE.to_vec(),
        )));
    }
    source_or_configured(registry, index, head)
}

/// OpenCode on Ollama accepts only the empty store, never a login or key.
pub fn validate_opencode_material(
    route: OpenCodeRoute,
    versioned: bool,
    bytes: &[u8],
) -> Result<(), MaterialError> {
    let login = crate::opencode_chatgpt_auth::valid(bytes);
    let allowed = match route {
        OpenCodeRoute::Subscription => versioned && login,
        OpenCodeRoute::ResponsesProxy => !login,
        OpenCodeRoute::Ollama => bytes == aq_admission::EMPTY_OPENCODE_STORE,
    };
    allowed.then_some(()).ok_or(MaterialError::Scope)
}
