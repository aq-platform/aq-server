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

pub(crate) fn legacy_fingerprint(
    contract: &EventContract,
) -> Result<Option<String>, crate::model::ModelError> {
    if !contract.scopes.contains("project") || !contract.scopes.contains(PROJECT_SCOPE_PATTERN) {
        return Ok(None);
    }
    let mut legacy = contract.clone();
    legacy.scopes.remove(PROJECT_SCOPE_PATTERN);
    legacy.fingerprint().map(Some)
}

/// Delivery admitted before project specialization still joins on literal
/// `project` and the original event fingerprint. Only the immutable caller and
/// handle can establish this. A missing project grant is insufficient.
pub(crate) fn legacy_delivery(
    state: &crate::runner::State,
    producer: &str,
    epoch: u64,
    envelope: &crate::model::EventEnvelope,
) -> Result<bool, crate::model::ModelError> {
    if producer != "aq.host.bridge@1"
        || envelope.producer != producer
        || envelope.contract.name != "aq.delivery.completed"
    {
        return Ok(false);
    }
    // On lost ACK, retain the original scope even after the caller has
    // settled. The engine still checks the digest of the entire envelope.
    let key = crate::model::digest(&(producer, epoch, &envelope.event_id))?;
    if let Some(accepted) = state.events.get(&key) {
        return Ok(accepted.envelope.scope == "project");
    }
    let Some(id) = envelope.causation.as_ref() else {
        return Ok(false);
    };
    let Some(intent) = state.intents.get(id) else {
        return Ok(false);
    };
    let Some(run) = state.runs.get(&intent.run) else {
        return Ok(false);
    };
    let Some(artifact) = state.artifacts.get(&run.artifact) else {
        return Ok(false);
    };
    let Some(contract) = &intent.command.asynchronous else {
        return Ok(false);
    };
    let registry = &artifact.content.registry;
    let Some(completion) = registry.events.get(&contract.completion_event) else {
        return Ok(false);
    };
    Ok(intent.authority.scope == "project"
        && intent.authority == run.authority
        && artifact.content.playbook.scope == "project"
        && crate::ASYNC_DELIVERY_COMMANDS.contains(&intent.command.name.as_str())
        && registry.commands.get(&intent.command.name) == Some(&intent.command)
        && contract.completion_event == envelope.contract.name
        && completion.fingerprint()? == envelope.contract.fingerprint
        && intent.handle.is_some()
        && intent.handle.as_ref() == envelope.correlation.get(&contract.correlation_field))
}

/// Resolve the variant from installed immutable contracts, including historical
/// plugin contracts retained by an existing run, rather than the current catalog.
pub(crate) fn envelope<'a>(
    envelope: &mut crate::model::EventEnvelope,
    contracts: impl Iterator<Item = &'a EventContract>,
) -> Result<(), crate::model::ModelError> {
    for contract in contracts.filter(|c| c.name == envelope.contract.name) {
        if contract.fingerprint()? == envelope.contract.fingerprint
            || legacy_fingerprint(contract)?.as_ref() == Some(&envelope.contract.fingerprint)
        {
            envelope.contract.fingerprint = event(contract.clone()).fingerprint()?;
            break;
        }
    }
    Ok(())
}

#[test]
fn scoped_listener_recognizes_only_its_own_outbox_contract() {
    let registry: Registry = serde_json::from_str(include_str!(
        "../../../vendor/aq-host-catalog-2.3.0/registry.json"
    ))
    .unwrap();
    let source = &registry.events["aq.work.result_ready"];
    let mut specialized = event(source.clone());
    let keys: Vec<_> = crate::event_keys(&specialized).collect();
    let key = |c: &EventContract| (c.name.clone(), c.fingerprint().unwrap());
    assert_eq!(keys, [key(&specialized), key(source)]);
    assert_eq!(crate::event_keys(source).collect::<Vec<_>>(), [key(source)]);
    let mut stale = source.clone();
    stale.version = "stale".into();
    assert!(!keys.contains(&key(&stale)));
    let mut changed = source.clone();
    changed.trusted_producers.clear();
    assert!(!keys.contains(&key(&changed)));
    specialized.scopes.remove("project");
    assert_eq!(
        crate::event_keys(&specialized).collect::<Vec<_>>(),
        [key(&specialized)]
    );
}
