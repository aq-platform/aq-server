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
//!
//! Only a poll that reaches offer assembly checks the runtime and records it
//! in full. Every other answered poll on the same boot ([`renew`]) keeps that
//! evidence current: a node whose slots are all busy or held polls with zero
//! slots to keep `docker_local_bind_paths` fresh, and after the database was
//! busy (503 `database_busy`) its first answered poll clears `poll_stale`.
//! A refused poll changes nothing, so the last good evidence stays valid for
//! its own window and then goes stale.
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

/// `node` was answered a poll on `boot` at `observed_at_ms` that did not reach
/// offer assembly, which checks the runtime. The boot's runtime (backend and
/// confinement) is fixed when the boot registers, so the evidence its last
/// full poll recorded is renewed when this poll advertises the same workspace
/// support. Nothing is renewed for another boot, for a node with no full poll
/// in this process, or for a poll whose workspace support differs: its next
/// full poll records what it advertises. Returns whether it was renewed.
pub fn renew(node: Uuid, boot: Uuid, workspace_bind_paths: bool, observed_at_ms: i64) -> bool {
    let mut memory = MEMORY.lock().unwrap_or_else(|e| e.into_inner());
    match memory.get_mut(&node) {
        Some(last) if last.boot == boot && last.workspace_bind_paths == workspace_bind_paths => {
            last.observed_at_ms = last.observed_at_ms.max(observed_at_ms);
            true
        }
        _ => false,
    }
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
    fn an_answered_poll_on_the_same_boot_renews_the_last_full_poll() {
        let (node, boot) = (Uuid::new_v4(), Uuid::new_v4());
        // No full poll in this process: nothing to renew.
        assert!(!renew(node, boot, true, 5));
        assert_eq!(recall(node), None);
        let full = Observed {
            boot,
            docker_local: true,
            container: true,
            workspace_bind_paths: true,
            observed_at_ms: 10,
        };
        observe(node, full);
        // Polls refused with 503 record nothing; the next answered one renews.
        assert!(renew(node, boot, true, 70_000));
        assert_eq!(
            recall(node),
            Some(Observed {
                observed_at_ms: 70_000,
                ..full
            })
        );
        // A reordered, older answer does not move the evidence back.
        assert!(renew(node, boot, true, 20));
        assert_eq!(recall(node).unwrap().observed_at_ms, 70_000);
        // Another boot, or other workspace support, renews nothing.
        assert!(!renew(node, Uuid::new_v4(), true, 80_000));
        assert!(!renew(node, boot, false, 80_000));
        assert_eq!(recall(node).unwrap().observed_at_ms, 70_000);
        // A full poll still records what it advertises.
        let rebooted = Observed {
            boot: Uuid::new_v4(),
            observed_at_ms: 90_000,
            ..full
        };
        observe(node, rebooted);
        assert!(!renew(node, boot, true, 95_000));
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
