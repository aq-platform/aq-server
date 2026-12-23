//! What each node's latest offer poll advertised about the hosted workspace
//! runtime: its backend, container confinement and workspace bind paths.
//!
//! The poll decides admission from its own request. This memory is only the
//! evidence `task.admission.inspect` reports between polls, so it is
//! process-local, one entry per node, and names the boot that polled.
//!
//! Every poll, including one with zero available slots, also records the
//! slots it advertised, per node slot: an admitted node with no idle slot is
//! evidence that the qualification alone does not show.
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

/// What one slot of a node advertised in its latest poll.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlotPoll {
    pub boot: Uuid,
    pub slot: u32,
    /// The poll's `available.slots`.
    pub available: u32,
    pub observed_at_ms: i64,
}

static SLOTS: Mutex<BTreeMap<(Uuid, u32), SlotPoll>> = Mutex::new(BTreeMap::new());

/// `slot` of `node` polled with `poll`.
pub fn polled(node: Uuid, poll: SlotPoll) {
    let mut memory = SLOTS.lock().unwrap_or_else(|e| e.into_inner());
    let key = (node, poll.slot);
    if memory.len() >= MAX_NODES && !memory.contains_key(&key) {
        memory.clear();
    }
    memory.insert(key, poll);
}

/// The latest poll of each slot of `node`, on whichever boot polled it.
pub fn slot_polls(node: Uuid) -> Vec<SlotPoll> {
    SLOTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .range((node, 0)..=(node, u32::MAX))
        .map(|(_, poll)| *poll)
        .collect()
}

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

    #[test]
    fn each_slot_keeps_its_latest_poll_and_nodes_do_not_mix() {
        let (node, other) = (Uuid::new_v4(), Uuid::new_v4());
        let boot = Uuid::new_v4();
        let idle = SlotPoll {
            boot,
            slot: 1,
            available: 1,
            observed_at_ms: 1,
        };
        polled(node, idle);
        let busy = SlotPoll {
            slot: 2,
            available: 0,
            ..idle
        };
        polled(node, busy);
        polled(other, idle);
        assert_eq!(slot_polls(node), [idle, busy]);
        let claimed = SlotPoll {
            available: 0,
            observed_at_ms: 2,
            ..idle
        };
        polled(node, claimed);
        assert_eq!(slot_polls(node), [claimed, busy]);
        assert_eq!(slot_polls(other), [idle]);
        assert!(slot_polls(Uuid::new_v4()).is_empty());
    }
}
