//! Grouping overdue transitions under their first actionable cause. A
//! transition whose task waits, directly or through other tasks, on another
//! overdue transition's task is a symptom: it joins that cause's finding.
//! Each waiting task belongs to exactly one finding, the earliest-due cause
//! upstream of it, so one fix is driven once rather than per task.
use super::{Observation, Transition};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use uuid::Uuid;

pub struct Group<'a> {
    pub root: &'a Transition,
    /// Downstream tasks waiting on the cause, with their projects when known.
    pub affected: BTreeMap<Uuid, Option<Uuid>>,
    /// Overdue transitions grouped under this cause.
    pub symptoms: Vec<&'a Transition>,
}

type Key = (u64, u64, Uuid, Uuid);
fn key(t: &Transition) -> Key {
    (t.expected_by_ms, t.since_ms, t.task, t.subject)
}

/// Tasks that wait on `task` through dependency edges, excluding `task`.
fn downstream(children: &BTreeMap<Uuid, Vec<Uuid>>, task: Uuid) -> BTreeSet<Uuid> {
    let mut seen = BTreeSet::new();
    let mut queue = VecDeque::from([task]);
    while let Some(next) = queue.pop_front() {
        for &child in children.get(&next).into_iter().flatten() {
            if child != task && seen.insert(child) {
                queue.push_back(child);
            }
        }
    }
    seen
}

/// Whether `t` waits on `u`: the same task, or downstream of it.
fn waits_on(reach: &BTreeMap<Uuid, BTreeSet<Uuid>>, t: &Transition, u: &Transition) -> bool {
    t.task == u.task || reach[&u.task].contains(&t.task)
}

pub fn group(obs: &Observation) -> Vec<Group<'_>> {
    let mut overdue: Vec<&Transition> = obs
        .transitions
        .iter()
        .filter(|t| obs.now_ms >= t.expected_by_ms)
        .collect();
    overdue.sort_by_key(|t| key(t));
    let mut children: BTreeMap<Uuid, Vec<Uuid>> = BTreeMap::new();
    for edge in &obs.edges {
        children
            .entry(edge.upstream)
            .or_default()
            .push(edge.downstream);
    }
    let reach: BTreeMap<Uuid, BTreeSet<Uuid>> = overdue
        .iter()
        .map(|t| (t.task, downstream(&children, t.task)))
        .collect();
    // A root waits on no earlier-due overdue transition. In a cycle, or on
    // one task, the earliest due of the mutually waiting transitions leads.
    let roots: Vec<&Transition> = overdue
        .iter()
        .copied()
        .filter(|t| {
            !overdue.iter().any(|u| {
                !std::ptr::eq(*t, *u) && waits_on(&reach, t, u) && {
                    let mutual = waits_on(&reach, u, t);
                    !mutual || key(u) < key(t)
                }
            })
        })
        .collect();
    let first = |task: Uuid| {
        roots
            .iter()
            .position(|r| r.task != task && reach[&r.task].contains(&task))
    };
    let mut groups: Vec<Group> = roots
        .iter()
        .map(|root| Group {
            root,
            affected: BTreeMap::new(),
            symptoms: Vec::new(),
        })
        .collect();
    for t in overdue
        .iter()
        .filter(|t| !roots.iter().any(|r| std::ptr::eq(**t, *r)))
    {
        let at = roots
            .iter()
            .position(|r| r.task == t.task)
            .or_else(|| first(t.task));
        if let Some(at) = at {
            groups[at].symptoms.push(t);
        }
    }
    let projects: BTreeMap<Uuid, Uuid> = obs.tasks.iter().map(|v| (v.task, v.project)).collect();
    let root_tasks: BTreeSet<Uuid> = roots.iter().map(|r| r.task).collect();
    let all: BTreeSet<Uuid> = roots
        .iter()
        .flat_map(|r| reach[&r.task].iter().copied())
        .collect();
    for task in all.difference(&root_tasks) {
        if let Some(at) = first(*task) {
            groups[at]
                .affected
                .insert(*task, projects.get(task).copied());
        }
    }
    groups
}
