//! What each node's latest offer poll advertised about the hosted workspace
//! runtime: its backend, container confinement and workspace bind paths.
//!
//! The poll decides admission from its own request. This memory is only the
//! evidence `task.admission.inspect` reports between polls, so it is
//! process-local, one entry per node, and names the boot that polled.
use std::{collections::BTreeMap, sync::Mutex};
use uuid::Uuid;

/// Nodes remembered at once; past this the memory starts over.
const MAX_NODES: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Observed {
    pub boot: Uuid,
    /// The registered runtime is `docker_local`.
    pub docker_local: bool,
    /// The poll offered container confinement.
    pub container: bool,
    /// The worker advertised workspace support: node Git and its private
    /// state-directory (bind path) mapping.
    pub workspace_bind_paths: bool,
    pub observed_at_ms: i64,
}

static MEMORY: Mutex<BTreeMap<Uuid, Observed>> = Mutex::new(BTreeMap::new());

/// `node` polled with `observed`.
pub fn observe(node: Uuid, observed: Observed) {
    let mut memory = MEMORY.lock().unwrap_or_else(|e| e.into_inner());
    if memory.len() >= MAX_NODES && !memory.contains_key(&node) {
        memory.clear();
    }
    memory.insert(node, observed);
}

/// What `node` last advertised, on whichever boot polled last.
pub fn recall(node: Uuid) -> Option<Observed> {
    MEMORY
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&node)
        .copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_latest_poll_of_a_node_replaces_its_earlier_boot() {
        let (node, other) = (Uuid::new_v4(), Uuid::new_v4());
        let first = Observed {
            boot: Uuid::new_v4(),
            docker_local: true,
            container: true,
            workspace_bind_paths: false,
            observed_at_ms: 1,
        };
        observe(node, first);
        assert_eq!(recall(node), Some(first));
        assert_eq!(recall(other), None);
        let rebooted = Observed {
            boot: Uuid::new_v4(),
            workspace_bind_paths: true,
            observed_at_ms: 2,
            ..first
        };
        observe(node, rebooted);
        assert_eq!(recall(node), Some(rebooted));
    }
}
