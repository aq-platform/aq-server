//! Process-local work bounds. These are not execution grants or task ownership.
use std::{
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
    sync::Mutex,
    time::{Duration, Instant},
};
use uuid::Uuid;

pub struct Gate {
    maximum: usize,
    active: Mutex<BTreeSet<(Uuid, u32)>>,
}
impl Gate {
    pub fn new(maximum: usize) -> Self {
        Self {
            maximum,
            active: Mutex::new(BTreeSet::new()),
        }
    }
    pub fn enter(&self, node: Uuid) -> Option<Permit<'_>> {
        self.enter_slot(node, 1)
    }
    pub fn enter_slot(&self, node: Uuid, slot: u32) -> Option<Permit<'_>> {
        let mut active = self.active.lock().ok()?;
        if active.len() >= self.maximum || !active.insert((node, slot)) {
            return None;
        }
        Some(Permit {
            gate: self,
            node,
            slot,
        })
    }
}
/// The server's assemblers: one per node slot, `offer_assemblies` in all.
pub fn enter(node: Uuid, slot: u32) -> Option<Permit<'static>> {
    static ASSEMBLERS: std::sync::OnceLock<Gate> = std::sync::OnceLock::new();
    let sized = || Gate::new(crate::limits::current().offer_assemblies);
    ASSEMBLERS.get_or_init(sized).enter_slot(node, slot)
}
/// One assembler per task in this server: the slots of a node, and several
/// nodes, poll at the same time and would otherwise all assemble the task at
/// the head of the queue, contend for its one source export and lose at
/// publication. A slot that finds the task taken goes on with the next task.
pub fn claim_task(
    project: Uuid,
    task: Uuid,
    node: Uuid,
    slot: u32,
    poll_operation: Uuid,
) -> Result<TaskClaim, Contention> {
    let mut tasks = TASKS.lock().unwrap_or_else(|e| e.into_inner());
    match tasks.entry(task) {
        Entry::Occupied(mut entry) => {
            let owner = entry.get_mut();
            let now = Instant::now();
            let observation = (owner.project == project && now >= owner.next_sample).then(|| {
                owner.next_sample = now + Duration::from_secs(15);
                Box::new(owner.snapshot(now))
            });
            Err(Contention { observation })
        }
        Entry::Vacant(entry) => {
            let start = Instant::now();
            entry.insert(AssemblyOwner {
                project,
                claim_id: Uuid::new_v4(),
                poll_operation,
                node,
                slot,
                start,
                stage: "task context",
                waiting_for: "task context and prerequisites",
                git_operation_id: None,
                git_refusal: None,
                stage_start: start,
                wait_start: start,
                next_sample: start,
            });
            Ok(TaskClaim(task))
        }
    }
}

#[derive(Debug)]
pub struct Contention {
    pub observation: Option<Box<Observation>>,
}

#[derive(Debug, serde::Serialize)]
pub struct Observation {
    pub claim_id: Uuid,
    pub poll_operation_id: Uuid,
    pub owner_node: Uuid,
    pub owner_slot: u32,
    pub stage: &'static str,
    pub waiting_for: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub git_operation_id: Option<Uuid>,
    /// The bounded aq-git refusal of `git_operation_id`, when Git refused it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub git_refusal: Option<GitRefusal>,
    pub wait_ms: u64,
    pub stage_ms: u64,
    pub claim_ms: u64,
}

struct AssemblyOwner {
    project: Uuid,
    claim_id: Uuid,
    poll_operation: Uuid,
    node: Uuid,
    slot: u32,
    start: Instant,
    stage: &'static str,
    waiting_for: &'static str,
    git_operation_id: Option<Uuid>,
    git_refusal: Option<GitRefusal>,
    stage_start: Instant,
    wait_start: Instant,
    next_sample: Instant,
}

impl AssemblyOwner {
    fn snapshot(&self, now: Instant) -> Observation {
        Observation {
            claim_id: self.claim_id,
            poll_operation_id: self.poll_operation,
            owner_node: self.node,
            owner_slot: self.slot,
            stage: self.stage,
            waiting_for: self.waiting_for,
            git_operation_id: self.git_operation_id,
            git_refusal: self.git_refusal.clone(),
            wait_ms: now.duration_since(self.wait_start).as_millis() as u64,
            stage_ms: now.duration_since(self.stage_start).as_millis() as u64,
            claim_ms: now.duration_since(self.start).as_millis() as u64,
        }
    }
}

static TASKS: Mutex<BTreeMap<Uuid, AssemblyOwner>> = Mutex::new(BTreeMap::new());

/// Sample only a live claim in the requested project.
pub fn current(project: Uuid, task: Uuid) -> Option<Observation> {
    let tasks = TASKS.lock().unwrap_or_else(|e| e.into_inner());
    let owner = tasks.get(&task).filter(|owner| owner.project == project)?;
    Some(owner.snapshot(Instant::now()))
}

pub struct TaskClaim(Uuid);
impl TaskClaim {
    pub fn task_id(&self) -> Uuid {
        self.0
    }

    pub fn observation(&self) -> Observation {
        let tasks = TASKS.lock().unwrap_or_else(|e| e.into_inner());
        tasks[&self.0].snapshot(Instant::now())
    }

    pub fn stage(&self, stage: &'static str) {
        let mut tasks = TASKS.lock().unwrap_or_else(|e| e.into_inner());
        let owner = tasks.get_mut(&self.0).expect("live task claim");
        let now = Instant::now();
        owner.stage = stage;
        owner.waiting_for = stage;
        owner.git_operation_id = None;
        owner.git_refusal = None;
        owner.stage_start = now;
        owner.wait_start = now;
        owner.next_sample = now;
    }

    pub fn waiting_for(&self, operation: &'static str) {
        self.waiting_for_operation(operation, None);
    }

    pub fn waiting_for_git(&self, step: &'static str, operation: Uuid) {
        self.waiting_for_operation(step, Some(operation));
    }

    fn waiting_for_operation(&self, operation: &'static str, git_operation_id: Option<Uuid>) {
        let mut tasks = TASKS.lock().unwrap_or_else(|e| e.into_inner());
        let owner = tasks.get_mut(&self.0).expect("live task claim");
        if (owner.waiting_for, owner.git_operation_id) != (operation, git_operation_id) {
            if owner.git_operation_id != git_operation_id {
                owner.git_refusal = None;
            }
            owner.waiting_for = operation;
            owner.git_operation_id = git_operation_id;
            let now = Instant::now();
            owner.wait_start = now;
            owner.next_sample = now;
        }
    }
}
impl TaskClaim {
    /// aq-git refused the Git operation this claim is waiting for.
    /// `code` must already be bounded; `retry_after_ms` is when a parked
    /// scope next asks Git.
    pub fn git_refused(
        &self,
        operation: Uuid,
        code: Option<String>,
        operation_state: Option<&'static str>,
        retry_after_ms: Option<u64>,
    ) {
        let mut tasks = TASKS.lock().unwrap_or_else(|e| e.into_inner());
        let owner = tasks.get_mut(&self.0).expect("live task claim");
        if owner.git_operation_id == Some(operation) {
            owner.git_refusal = Some(GitRefusal {
                code,
                operation_state,
                retry_after_ms,
            });
        }
    }
}

/// The bounded part of an aq-git refusal: no adapter message or details.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct GitRefusal {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    /// `pending`, `complete` or `failed`; absent when the response omitted it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operation_state: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u64>,
}

impl Drop for TaskClaim {
    fn drop(&mut self) {
        TASKS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.0);
    }
}
pub struct Permit<'a> {
    gate: &'a Gate,
    node: Uuid,
    slot: u32,
}
impl Drop for Permit<'_> {
    fn drop(&mut self) {
        if let Ok(mut active) = self.gate.active.lock() {
            active.remove(&(self.node, self.slot));
        }
    }
}
/// Leave enough validity for the next poll; this never extends a report.
pub fn deliverable(snapshot: &aq_selection::CapabilitySnapshot, now: u64) -> bool {
    window(snapshot.observed_at_ms, snapshot.expires_at_ms, now)
}
/// A heartbeat may replace a late snapshot only if the node still reports
/// the same installation and the new report has its own delivery window.
pub fn refresh(
    snapshot: &mut aq_selection::CapabilitySnapshot,
    current: aq_selection::CapabilitySnapshot,
    now: u64,
) -> bool {
    if !deliverable(&current, now) || !snapshot.carried_by(&current) {
        return false;
    }
    *snapshot = current;
    true
}
fn window(observed: u64, expires: u64, now: u64) -> bool {
    observed <= now
        && now < expires
        && expires - now >= expires.saturating_sub(observed).min(30000) / 2
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn late_assembly_waits_for_a_fresh_report_without_extending_validity() {
        assert!(window(1000, 31000, 1000));
        assert!(window(1000, 31000, 16000));
        assert!(!window(1000, 31000, 16001));
        assert!(!window(1000, 31000, 31000));
        assert!(!window(1000, 31000, 999));
        assert!(window(1000, 2000, 1400));
        assert!(!window(1000, 2000, 1600));
    }
    #[test]
    fn slow_assembly_resumes_only_with_equivalent_fresh_inventory() {
        let mut original = aq_selection::CapabilitySnapshot {
            target: aq_selection::ExecutionTarget::Worker {
                node_id: Uuid::from_u128(1),
                boot_id: Uuid::from_u128(2),
            },
            backend_kind: None,
            revision: 8,
            observed_at_ms: 1000,
            expires_at_ms: 31000,
            harnesses: vec![],
            credential_bindings: vec![],
            material_delivery: None,
        };
        let mut current = original.clone();
        assert!(!refresh(&mut original, current.clone(), 20000));
        current.observed_at_ms = 18000;
        current.expires_at_ms = 48000;
        current.revision = 7;
        assert!(!refresh(&mut original, current.clone(), 20000));
        current.revision = 9;
        let mut rebooted = current.clone();
        rebooted.target = aq_selection::ExecutionTarget::Worker {
            node_id: Uuid::from_u128(1),
            boot_id: Uuid::from_u128(3),
        };
        assert!(!refresh(&mut original, rebooted, 20000));
        assert_eq!(original.expires_at_ms, 31000);
        assert!(refresh(&mut original, current, 20000));
        assert_eq!((original.revision, original.expires_at_ms), (9, 48000));
    }
    #[tokio::test]
    async fn siblings_observe_one_claim_and_a_canceled_assembler_releases_it() {
        use tokio::sync::oneshot;

        let [project, task, node, poll] = std::array::from_fn(|_| Uuid::new_v4());
        let (reading, entered) = oneshot::channel();
        let (reply, delayed_source) = oneshot::channel::<()>();
        let (exporting, advanced) = oneshot::channel();
        let assembler = tokio::spawn(async move {
            let claim = claim_task(project, task, node, 2, poll).unwrap();
            claim.stage("initial source read");
            claim.waiting_for("repo.retain_ref");
            reading.send(()).unwrap();
            delayed_source.await.unwrap();
            claim.stage("source export verification");
            exporting.send(()).unwrap();
            std::future::pending::<()>().await;
            drop(claim);
        });
        entered.await.unwrap();
        let contend = |slot| claim_task(project, task, node, slot, Uuid::new_v4());
        assert!(current(Uuid::new_v4(), task).is_none());
        let first = contend(3).err().unwrap().observation.unwrap();
        assert_eq!(first.poll_operation_id, poll);
        assert_eq!((first.owner_node, first.owner_slot), (node, 2));
        assert_eq!(first.stage, "initial source read");
        assert_eq!(first.waiting_for, "repo.retain_ref");
        assert!(first.claim_ms >= first.stage_ms && first.stage_ms >= first.wait_ms);
        assert!(contend(4).err().unwrap().observation.is_none());
        assert_eq!(current(project, task).unwrap().claim_id, first.claim_id);

        reply.send(()).unwrap();
        advanced.await.unwrap();
        let next = contend(4).err().unwrap().observation.unwrap();
        assert_eq!(next.claim_id, first.claim_id);
        assert_eq!(next.stage, "source export verification");
        assert!(next.claim_ms >= first.claim_ms);
        assert!(contend(3).err().unwrap().observation.is_none());

        assembler.abort();
        assert!(assembler.await.unwrap_err().is_cancelled());
        assert!(current(project, task).is_none());
        let new = claim_task(project, task, node, 4, poll).unwrap();
        let current = new.observation();
        assert_ne!(current.claim_id, first.claim_id);
        assert_eq!(current.owner_slot, 4);
        assert_eq!(current.stage, "task context");
    }
    #[test]
    fn only_one_assembler_per_node_and_bounded_total_until_owner_drops() {
        let gate = Gate::new(2);
        let a = Uuid::from_u128(1);
        let b = Uuid::from_u128(2);
        let c = Uuid::from_u128(3);
        let first = gate.enter(a).unwrap();
        assert!(gate.enter(a).is_none());
        let second = gate.enter(b).unwrap();
        assert!(gate.enter(c).is_none());
        drop(first);
        let third = gate.enter(c).unwrap();
        assert!(gate.enter(a).is_none());
        drop(second);
        drop(third);
        assert!(gate.enter(a).is_some());
    }
}
