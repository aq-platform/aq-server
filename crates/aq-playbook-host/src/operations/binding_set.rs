use crate::{BindingSet, Engine, Storage, runner};
use runner::{State, StorageError, VersionedState};
use std::sync::Mutex;

/// Run the engine's regular install, activate and deactivate transitions
/// against a private snapshot. Publish once, including the history settled
/// by those transitions. A refused transition leaves the live catalog alone.
pub(crate) fn publish_bindings(
    engine: &Engine<impl Storage>,
    set: &BindingSet,
) -> runner::Result<()> {
    let loaded = engine.store.load(&engine.namespace)?;
    let revision = loaded.revision;
    let staged = Engine {
        store: Staged {
            snapshot: Mutex::new(loaded),
            protected: engine.store.protection_available(),
        },
        namespace: engine.namespace.clone(),
        owner: engine.owner.clone(),
        config: engine.config.clone(),
        metrics: Default::default(),
    };
    for artifact in &set.artifacts {
        let binding = &artifact.content.playbook.id;
        let current = staged.store.binding(binding);
        if current.is_some_and(|a| a.artifact == artifact.digest && a.authority == set.authority) {
            continue;
        }
        staged.install(artifact.clone())?;
        staged.activate_at(binding, &artifact.digest, set.authority.clone(), set.now_ms)?;
    }
    for binding in &set.removed {
        if let Some(current) = staged.store.binding(binding) {
            staged.deactivate_binding(binding, current.revision, set.now_ms)?;
        }
    }
    let staged = staged
        .store
        .snapshot
        .into_inner()
        .unwrap_or_else(|e| e.into_inner());
    if staged.revision != revision {
        engine
            .store
            .compare_and_swap(&engine.namespace, &engine.owner, revision, &staged.state)?;
    }
    Ok(())
}

struct Staged {
    snapshot: Mutex<VersionedState>,
    protected: bool,
}

impl Staged {
    fn binding(&self, binding: &str) -> Option<runner::Activation> {
        let snapshot = self.snapshot.lock().unwrap_or_else(|e| e.into_inner());
        snapshot.state.bindings.get(binding).cloned()
    }
}

impl Storage for Staged {
    fn protection_available(&self) -> bool {
        self.protected
    }

    fn load(&self, _: &str) -> Result<VersionedState, StorageError> {
        let mut loaded = self
            .snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        loaded.state.settled.clear();
        Ok(loaded)
    }

    fn compare_and_swap(
        &self,
        _: &str,
        _: &str,
        expected: u64,
        state: &State,
    ) -> Result<u64, StorageError> {
        let mut loaded = self.snapshot.lock().unwrap_or_else(|e| e.into_inner());
        if loaded.revision != expected {
            return Err(StorageError::Conflict);
        }
        let previous = std::mem::take(&mut loaded.state.settled);
        loaded.state = state.clone();
        loaded.state.settled.splice(..0, previous);
        loaded.revision += 1;
        Ok(loaded.revision)
    }

    fn acquire(&self, _: &str, _: &str) -> Result<(), StorageError> {
        Err(StorageError::Ownership)
    }

    fn release(&self, _: &str, _: &str) -> Result<(), StorageError> {
        Err(StorageError::Ownership)
    }
}

/// All assignment changes share one catalog snapshot. Existing runs and accepted
/// events retain the engine's frozen artifacts and dependency manifests.
#[cfg(feature = "scoped_playbooks")]
pub(crate) fn reconcile_projects(
    engine: &Engine<impl Storage>,
    artifacts: &[crate::model::Artifact],
    desired: &std::collections::BTreeMap<String, crate::ProjectActivation>,
    legacy: &[String],
    now_ms: i64,
) -> runner::Result<()> {
    let (staged, revision, policy) = stage_artifacts(engine, artifacts)?;
    for (binding, activation) in desired {
        if staged.store.binding(binding).is_some_and(|a| {
            a.artifact == activation.artifact && a.authority == activation.authority
        }) {
            continue;
        }
        staged.activate_at(
            binding,
            &activation.artifact,
            activation.authority.clone(),
            now_ms,
        )?;
    }
    let snapshot = staged.snapshot()?;
    for (binding, activation) in &snapshot.bindings {
        if (binding.starts_with("project.") || legacy.contains(binding))
            && !desired.contains_key(binding)
        {
            staged.deactivate_binding(binding, activation.revision, now_ms)?;
        }
    }
    commit_staged(engine, staged, revision, policy)
}

#[cfg(feature = "scoped_playbooks")]
fn stage_artifacts(
    engine: &Engine<impl Storage>,
    artifacts: &[crate::model::Artifact],
) -> runner::Result<(Engine<Staged>, u64, Option<runner::RetentionPolicy>)> {
    let loaded = engine.store.load(&engine.namespace)?;
    let revision = loaded.revision;
    let staged = Engine {
        store: Staged {
            snapshot: Mutex::new(loaded),
            protected: engine.store.protection_available(),
        },
        namespace: engine.namespace.clone(),
        owner: engine.owner.clone(),
        config: engine.config.clone(),
        metrics: Default::default(),
    };
    // Install every selected dependency before changing activations. A callable
    // that is not assigned to a project gets no event activation of its own.
    let state = staged.snapshot()?;
    let policy = state.retention.policy.clone();
    let mut installed = state.artifacts;
    let missing = artifacts.iter().any(|a| !installed.contains_key(&a.digest));
    if missing {
        let keep = installed.len().saturating_add(artifacts.len()) + 1;
        staged.set_retention_policy(runner::RetentionPolicy {
            artifact_keep: policy.artifact_keep.max(keep),
            ..policy.clone()
        })?;
    }
    for artifact in artifacts {
        if !installed.contains_key(&artifact.digest) {
            staged.install(artifact.clone())?;
            installed.insert(artifact.digest.clone(), artifact.clone());
        }
    }
    Ok((staged, revision, missing.then_some(policy)))
}

#[cfg(feature = "scoped_playbooks")]
fn commit_staged(
    engine: &Engine<impl Storage>,
    staged: Engine<Staged>,
    revision: u64,
    policy: Option<runner::RetentionPolicy>,
) -> runner::Result<()> {
    if let Some(policy) = policy {
        staged.set_retention_policy(policy)?;
    }
    let staged = staged
        .store
        .snapshot
        .into_inner()
        .unwrap_or_else(|e| e.into_inner());
    if staged.revision != revision {
        engine
            .store
            .compare_and_swap(&engine.namespace, &engine.owner, revision, &staged.state)?;
    }
    Ok(())
}

/// Give the engine's normal keyed admission a private view of the selected
/// artifact. Only the run and its receipt are published, together. No event,
/// schedule collection, catalog read or lost reply can observe this binding.
#[cfg(feature = "scoped_playbooks")]
pub(crate) fn admit_scoped(
    engine: &Engine<impl Storage>,
    artifacts: &[crate::model::Artifact],
    request: runner::KeyedAdmissionRequest,
    now_ms: i64,
) -> runner::Result<runner::KeyedAdmissionDisposition> {
    let refused = || runner::Error::Refused("invalid scoped manual admission".into());
    let project = request
        .authority
        .scope
        .strip_prefix("project:")
        .ok_or_else(refused)?;
    let root = artifacts
        .iter()
        .find(|a| {
            a.content.playbook.id == request.binding
                && request
                    .key
                    .ends_with(&format!("/manual/{}/project/{project}", a.digest))
        })
        .ok_or_else(refused)?;
    let (staged, revision, policy) = stage_artifacts(engine, artifacts)?;
    let binding = request.binding.clone();
    let previous = staged.store.binding(&binding);
    if previous.as_ref().is_some_and(|live| {
        !live.controls.calls_enabled
            || !live.controls.execution_enabled
            || live.authority.scope != request.authority.scope
    }) {
        return Err(refused());
    }
    let overlay = runner::Activation {
        artifact: root.digest.clone(),
        revision: request.expected_activation_revision,
        authority: request.authority.clone(),
        controls: runner::ActivationControls {
            event_starts_enabled: false,
            ..Default::default()
        },
    };
    let replace = |activation: Option<runner::Activation>| {
        let mut snapshot = staged
            .store
            .snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let bindings = &mut snapshot.state.bindings;
        if let Some(value) = activation {
            bindings.insert(binding.clone(), value);
        } else {
            bindings.remove(&binding);
        }
    };
    replace(Some(overlay));
    let result = staged.admit_once(request, now_ms)?;
    replace(previous);
    commit_staged(engine, staged, revision, policy)?;
    Ok(result)
}
