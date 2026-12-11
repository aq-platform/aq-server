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
