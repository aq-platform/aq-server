//! Scope-specialized contracts retain every field of their installed contract.
use crate::model::{CommandContract, EventContract, PROJECT_SCOPE_PATTERN, Registry};

pub fn event(mut contract: EventContract) -> EventContract {
    if contract.scopes.contains("project") {
        contract.scopes.insert(PROJECT_SCOPE_PATTERN.into());
    }
    contract
}

pub fn command(mut contract: CommandContract) -> CommandContract {
    if contract.scopes.contains("project") {
        contract.scopes.insert(PROJECT_SCOPE_PATTERN.into());
    }
    contract
}

pub fn registry(registry: &mut Registry) {
    for contract in registry.events.values_mut() {
        *contract = event(contract.clone());
    }
    for contract in registry.commands.values_mut() {
        *contract = command(contract.clone());
    }
}

pub(crate) fn legacy_command(contract: &CommandContract) -> Option<CommandContract> {
    if !contract.scopes.contains("project") || !contract.scopes.contains(PROJECT_SCOPE_PATTERN) {
        return None;
    }
    let mut legacy = contract.clone();
    legacy.scopes.remove(PROJECT_SCOPE_PATTERN);
    Some(legacy)
}

/// Resolve the variant from installed immutable contracts, including historical
/// plugin contracts retained by an existing run, rather than the current catalog.
pub(crate) fn envelope<'a>(
    envelope: &mut crate::model::EventEnvelope,
    contracts: impl Iterator<Item = &'a EventContract>,
) -> Result<(), crate::model::ModelError> {
    for contract in contracts.filter(|c| c.name == envelope.contract.name) {
        let mut legacy = contract.clone();
        if legacy.scopes.contains("project") {
            legacy.scopes.remove(PROJECT_SCOPE_PATTERN);
        }
        if contract.fingerprint()? == envelope.contract.fingerprint
            || legacy.fingerprint()? == envelope.contract.fingerprint
        {
            envelope.contract.fingerprint = event(contract.clone()).fingerprint()?;
            break;
        }
    }
    Ok(())
}
