//! Ready tasks a node's poll chose and then skipped, remembered between that node's polls.
//!
//! A poll skips at most `MAX_SKIPPED` chosen tasks (a route this node cannot serve, a refused
//! composition or source, an admission wait, ...). A skip is forgotten when the poll ends, so the
//! next poll chose the very same tasks from the head of the same ready page and spent its skips
//! on them again. The poll then ended before the scheduler ever turned to the further ready
//! pages, and a task behind those skipped ones was never assessed on that node: it stayed
//! `ready` with no reason while the node had an idle slot (rm CP5/G3, 2026-12-07).
//!
//! When a poll exhausts its skip budget, persistent refusals are remembered for its node for [`REMEMBER_MS`]. Until then the node's polls
//! pass over that task as blocked for the reason it was skipped, without spending a skip, so the
//! scan reaches the tasks behind it. The memory is per node: a task one node cannot run is still
//! offered to the next node that polls.
use std::{collections::BTreeMap, sync::Mutex};
use uuid::Uuid;

/// How long a node passes over a task it skipped: a few of its slots' poll intervals, and short
/// enough that a successor skipped on every poll still counts toward its stuck hold.
pub const REMEMBER_MS: u64 = 25_000;
/// Skips remembered at once; past this the memory starts over.
const MAX_REMEMBERED: usize = 4096;

/// (node, task) -> (reason, skipped at).
type Skips = BTreeMap<(Uuid, Uuid), (&'static str, u64)>;
static MEMORY: Mutex<Skips> = Mutex::new(BTreeMap::new());

/// `node`'s poll skipped `task` for `reason` at `now_ms`.
pub fn remember(node: Uuid, task: Uuid, reason: &'static str, now_ms: u64) {
    if let Ok(mut memory) = MEMORY.lock() {
        if memory.len() >= MAX_REMEMBERED && !memory.contains_key(&(node, task)) {
            memory.clear();
        }
        memory.insert((node, task), (reason, now_ms));
    }
}

/// Why `node` skipped `task`, while that skip is younger than [`REMEMBER_MS`].
pub fn recall(node: Uuid, task: Uuid, now_ms: u64) -> Option<&'static str> {
    let memory = MEMORY.lock().ok()?;
    let &(reason, at) = memory.get(&(node, task))?;
    (now_ms >= at && now_ms - at < REMEMBER_MS).then_some(reason)
}

/// `task` was offered: no node passes over it any longer.
pub fn forget(task: Uuid) {
    if let Ok(mut memory) = MEMORY.lock() {
        memory.retain(|(_, t), _| *t != task);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_skip_is_remembered_for_its_node_only_and_expires() {
        let (desktop, laptop, task) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        remember(desktop, task, "route_unserved", 1_000);
        assert_eq!(recall(desktop, task, 1_000), Some("route_unserved"));
        assert_eq!(
            recall(desktop, task, 1_000 + REMEMBER_MS - 1),
            Some("route_unserved")
        );
        // Another node still assesses the task in full.
        assert_eq!(recall(laptop, task, 1_000), None);
        // An expired skip, or a clock that went back, assesses again.
        assert_eq!(recall(desktop, task, 1_000 + REMEMBER_MS), None);
        assert_eq!(recall(desktop, task, 999), None);
        remember(laptop, task, "admission_wait", 1_000);
        forget(task);
        assert_eq!(recall(desktop, task, 1_000), None);
        assert_eq!(recall(laptop, task, 1_000), None);
    }
}
