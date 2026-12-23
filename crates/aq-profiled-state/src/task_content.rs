//! The content revision a result was made against. Graph moves a task's
//! `version` for every edit, including scheduling-only metadata (`aq:priority`,
//! the route, the class, harness preferences, story points, labels), so the
//! exact version an attempt was pinned to is no proof that the work changed.
//! A completion compares what the agent was asked to do instead: the task's
//! title, body and acceptance criteria and the edges (dependencies) it has.
use crate::native_offer::TaskContext;
use aq_admission::TaskRevision;
use serde_json::{Value, json};
use std::collections::BTreeSet;

fn text(value: &Value) -> Option<&str> {
    value.as_str()
}

/// The content of task `root` in a Graph context read (`node`, `edges`) or in
/// a retained startup projection (its root node and `edges`). Edges that name
/// a task this task blocks are left out, as the startup projection leaves
/// them out; every other edge of the task counts with its type and endpoints.
/// `None` when the record is not `root`'s task.
pub fn of(root: &str, node: &Value, edges: &[Value]) -> Option<Value> {
    if text(&node["id"]) != Some(root) || node["kind"] != "task" {
        return None;
    }
    let dependents: BTreeSet<&str> = edges
        .iter()
        .filter(|e| e["edge_type"] == "blocks" && text(&e["source"]) == Some(root))
        .filter_map(|e| text(&e["target"]))
        .filter(|target| *target != root)
        .collect();
    let mut links = BTreeSet::new();
    for edge in edges.iter().filter(|e| e["deleted"] != true) {
        let (source, target) = (text(&edge["source"])?, text(&edge["target"])?);
        if (source != root && target != root)
            || dependents.contains(source)
            || dependents.contains(target)
        {
            continue;
        }
        links.insert((text(&edge["edge_type"])?, source, target));
    }
    Some(json!({
        "title": node["title"],
        "body": node["body"],
        "acceptance_criteria": node["acceptance_criteria"],
        "content_type": node["content_type"],
        "edges": links.into_iter().collect::<Vec<_>>(),
    }))
}

/// The content of the retained startup projection (`ContextSnapshot`) of
/// `task`: its root node and edges.
pub fn of_snapshot(snapshot: &Value, task: &TaskRevision) -> Option<Value> {
    let root = task.task_id.to_string();
    let node = snapshot["nodes"]
        .as_array()?
        .iter()
        .find(|n| text(&n["id"]) == Some(root.as_str()))?;
    of(&root, node, snapshot["edges"].as_array()?)
}

/// The revision a completion of a result pinned to `pinned` should expect,
/// given the startup projection it was made against (`original`) and a
/// current Graph read of the same task. That is the current revision when
/// only scheduling metadata moved since `pinned`; `None` keeps `pinned` (it
/// is current, the read is not of this active task, or its content changed,
/// so that Graph refuses the stale version as before).
pub fn rebased(
    pinned: &TaskRevision,
    original: &Value,
    current: &TaskContext,
) -> Option<TaskRevision> {
    (completion_change(pinned, original, current)? == CompletionChange::Metadata)
        .then(|| current.revision.clone())
}

/// Only a verified merge may use the second case, after Graph confirms readiness.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CompletionChange {
    Metadata,
    AddedPrerequisites,
}

pub fn completion_change(
    pinned: &TaskRevision,
    original: &Value,
    current: &TaskContext,
) -> Option<CompletionChange> {
    let now = &current.revision;
    let raw = &current.context;
    if now.workspace_id != pinned.workspace_id
        || now.task_id != pinned.task_id
        || now.version <= pinned.version
        || now.content_revision < pinned.content_revision
        || current.truncated
        || raw["truncated"] != false
        || raw["node"]["task_state"] != "active"
        || raw["node"]["retired"] != false
        || raw["node"]["deleted"] != false
        || raw["node"]["version"] != json!(now.version)
        || raw["node"]["content_revision"] != json!(now.content_revision)
    {
        return None;
    }
    let root = pinned.task_id.to_string();
    let before = of_snapshot(original, pinned)?;
    let mut after = of(&root, &raw["node"], raw["edges"].as_array()?)?;
    if before == after {
        return Some(CompletionChange::Metadata);
    }
    if original["coverage"]["status"] != "complete" {
        return None;
    }
    // Drop only new incoming blocks edges. Every original edge must still
    // exist, and every other part of the assignment must match.
    let prior = before["edges"].as_array()?;
    after["edges"].as_array_mut()?.retain(|edge| {
        edge[0] != "blocks" || edge[2] != root || edge[1] == root || prior.contains(edge)
    });
    (before == after).then_some(CompletionChange::AddedPrerequisites)
}

/// Why a supervisor may not complete a verified exact merge at the current
/// version: the edit since admission changed what the work depends on.
pub const DEPENDENCIES_CHANGED: &str = "dependencies_changed";
pub const CONTENT_TYPE_CHANGED: &str = "content_type_changed";
pub const TASK_NOT_CURRENT: &str = "task_not_current_active_revision";

/// Task 353e5757: whether a supervisor may settle a verified exact merge at
/// the current revision `current` of a task admitted at `pinned`. Unlike
/// [`completion_change`], the operator's narrowing of the title, body or
/// acceptance criteria is allowed (as are labels, estimate and other Graph
/// metadata, which the startup projection does not carry). The task's
/// dependencies (its edges) and content type must be exactly those the
/// work was admitted with. The caller checks the workspace scope and role,
/// which AQ retains outside the projection. `Err` names the refusal.
pub fn operator_edit(
    pinned: &TaskRevision,
    original: &Value,
    current: &TaskContext,
) -> Result<(), &'static str> {
    let now = &current.revision;
    let raw = &current.context;
    if now.workspace_id != pinned.workspace_id
        || now.task_id != pinned.task_id
        || now.version <= pinned.version
        || now.content_revision < pinned.content_revision
        || current.truncated
        || raw["truncated"] != false
        || raw["node"]["task_state"] != "active"
        || raw["node"]["retired"] != false
        || raw["node"]["deleted"] != false
        || raw["node"]["version"] != json!(now.version)
        || raw["node"]["content_revision"] != json!(now.content_revision)
    {
        return Err(TASK_NOT_CURRENT);
    }
    let root = pinned.task_id.to_string();
    let before = of_snapshot(original, pinned).ok_or(TASK_NOT_CURRENT)?;
    let edges = raw["edges"].as_array().ok_or(TASK_NOT_CURRENT)?;
    let after = of(&root, &raw["node"], edges).ok_or(TASK_NOT_CURRENT)?;
    if before["edges"] != after["edges"] {
        return Err(DEPENDENCIES_CHANGED);
    }
    if before["content_type"] != after["content_type"] {
        return Err(CONTENT_TYPE_CHANGED);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_offer::GraphReadStamp;
    use uuid::Uuid;

    fn uid(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }
    fn pinned() -> TaskRevision {
        TaskRevision {
            workspace_id: uid(1),
            task_id: uid(2),
            version: 2,
            content_revision: 2,
        }
    }
    fn raw_node(version: u64, content_revision: u64) -> Value {
        json!({"id":uid(2),"workspace_id":uid(1),"kind":"task","version":version,
            "content_revision":content_revision,"title":"Fix the loop","body":"The body",
            "acceptance_criteria":"Tests pass","labels":["bug"],"task_state":"active",
            "verification":"unverified","content_type":"note","retired":false,"deleted":false,
            "metadata":{"aq:priority":1}})
    }
    fn edge(id: u128, source: u128, target: u128, kind: &str) -> Value {
        json!({"id":uid(id),"workspace_id":uid(1),"source":uid(source),"target":uid(target),
            "edge_type":kind,"description":null,"version":1,"source_revision":null,
            "target_revision":null,"deleted":false})
    }
    /// The startup projection of the task at version 2 with one dependency.
    fn snapshot() -> Value {
        let mut node = raw_node(2, 2);
        let node = node.as_object_mut().unwrap();
        node.remove("metadata");
        node.remove("workspace_id");
        node.insert("version".into(), json!("2"));
        node.insert("content_revision".into(), json!("2"));
        let mut dependency = edge(10, 3, 2, "blocks");
        let dependency = dependency.as_object_mut().unwrap();
        dependency.remove("deleted");
        dependency.remove("workspace_id");
        json!({"observed_at":"2026-11-29T04:00:00Z","projection":"authorized_scope",
            "root_ids":[uid(2)],"nodes":[node],"edges":[dependency],"pinned_revisions":[],
            "coverage":{"status":"complete","complete_for":"authorized_projection","reasons":[]}})
    }
    fn current(node: Value, edges: Vec<Value>) -> TaskContext {
        let context =
            json!({"node":node,"nodes":[],"edges":edges,"pinned_revisions":[],"truncated":false});
        TaskContext {
            revision: crate::native_offer::graph_task_revision(&context["node"], uid(1)).unwrap(),
            raw_json: context.to_string(),
            context,
            digest: String::new(),
            truncated: false,
            stamp: GraphReadStamp {
                requested_at_ms: 1,
                received_at_ms: 2,
                expires_at_ms: 30_001,
                response_digest: String::new(),
            },
        }
    }
    fn dependency() -> Vec<Value> {
        vec![edge(10, 3, 2, "blocks")]
    }

    #[test]
    fn a_priority_route_or_label_edit_rebases_on_the_current_version() {
        let mut node = raw_node(4, 2);
        node["metadata"] = json!({"aq:priority":50,"aq:route":{"class":"deep-high"},"aq:points":3});
        node["labels"] = json!(["bug", "urgent"]);
        // A task this task blocks is someone else's work: it is not content.
        let mut edges = dependency();
        edges.push(edge(11, 2, 4, "blocks"));
        let rebased = rebased(&pinned(), &snapshot(), &current(node, edges)).unwrap();
        assert_eq!((rebased.version, rebased.content_revision), (4, 2));
        // Graph may also move the logical revision for a metadata edit.
        let rebased = rebased_for(raw_node(5, 3), dependency()).unwrap();
        assert_eq!((rebased.version, rebased.content_revision), (5, 3));
    }

    fn rebased_for(node: Value, edges: Vec<Value>) -> Option<TaskRevision> {
        rebased(&pinned(), &snapshot(), &current(node, edges))
    }

    #[test]
    fn adding_or_removing_a_dependent_preserves_the_tasks_own_blockers() {
        // Startup omits outgoing blocks edges. Neither their addition nor
        // their removal changes the incoming blocker that the work used.
        for removed in [false, true] {
            let mut edges = dependency();
            if !removed {
                edges.push(edge(11, 2, 4, "blocks"));
            }
            let revision = rebased_for(raw_node(4, 3), edges).unwrap();
            assert_eq!((revision.version, revision.content_revision), (4, 3));
        }
    }

    #[test]
    fn a_content_or_dependency_edit_keeps_the_pinned_version() {
        for (field, value) in [
            ("title", json!("Another title")),
            ("body", json!("Another body")),
            ("acceptance_criteria", json!("Other criteria")),
            ("content_type", json!("decision")),
        ] {
            let mut node = raw_node(3, 3);
            node[field] = value;
            assert_eq!(rebased_for(node, dependency()), None, "{field}");
        }
        assert_eq!(
            rebased_for(raw_node(3, 3), vec![]),
            None,
            "a removed dependency"
        );
        let mut edges = dependency();
        edges.push(edge(12, 5, 2, "blocks"));
        assert_eq!(
            rebased_for(raw_node(3, 3), edges),
            None,
            "an added dependency"
        );
        let mut edges = dependency();
        edges[0]["edge_type"] = json!("relates_to");
        assert_eq!(
            rebased_for(raw_node(3, 3), edges),
            None,
            "a changed edge type"
        );
    }

    #[test]
    fn only_additions_can_wait_for_prerequisite_completion() {
        let classify =
            |node, edges| completion_change(&pinned(), &snapshot(), &current(node, edges));
        let extra = edge(11, 4, 2, "blocks");
        let mut edges = dependency();
        edges.push(extra.clone());
        assert_eq!(
            classify(raw_node(3, 3), edges.clone()),
            Some(CompletionChange::AddedPrerequisites)
        );
        let mut partial = snapshot();
        partial["coverage"]["status"] = json!("partial");
        assert_eq!(
            completion_change(&pinned(), &partial, &current(raw_node(3, 3), edges.clone())),
            None
        );
        assert_eq!(classify(raw_node(3, 3), vec![extra]), None);
        let mut edited = raw_node(3, 3);
        edited["acceptance_criteria"] = json!("New criteria");
        assert_eq!(classify(edited, edges.clone()), None);
        edges.push(edge(12, 5, 2, "relates_to"));
        assert_eq!(classify(raw_node(3, 3), edges), None);
    }

    #[test]
    fn an_operator_may_narrow_the_text_but_not_the_dependencies() {
        let edit = |node, edges| operator_edit(&pinned(), &snapshot(), &current(node, edges));
        let mut narrowed = raw_node(3, 3);
        narrowed["title"] = json!("Fix the loop (server half)");
        narrowed["acceptance_criteria"] = json!("Server tests pass");
        narrowed["labels"] = json!(["bug", "server"]);
        narrowed["metadata"]["aq:story_points"] = json!(2);
        assert_eq!(edit(narrowed.clone(), dependency()), Ok(()));
        // The same edit is still a content change for automatic completion.
        assert_eq!(rebased_for(narrowed.clone(), dependency()), None);
        let mut added = dependency();
        added.push(edge(12, 5, 2, "blocks"));
        assert_eq!(edit(narrowed.clone(), added), Err(DEPENDENCIES_CHANGED));
        assert_eq!(edit(narrowed.clone(), vec![]), Err(DEPENDENCIES_CHANGED));
        let mut kind = narrowed.clone();
        kind["content_type"] = json!("decision");
        assert_eq!(edit(kind, dependency()), Err(CONTENT_TYPE_CHANGED));
        let mut closed = narrowed;
        closed["task_state"] = json!("canceled");
        assert_eq!(edit(closed, dependency()), Err(TASK_NOT_CURRENT));
        assert_eq!(edit(raw_node(2, 2), dependency()), Err(TASK_NOT_CURRENT));
    }

    #[test]
    fn only_a_newer_version_of_the_same_active_task_rebases() {
        assert_eq!(rebased_for(raw_node(2, 2), dependency()), None, "unchanged");
        assert_eq!(rebased_for(raw_node(1, 1), dependency()), None, "older");
        for (field, value) in [
            ("task_state", json!("canceled")),
            ("retired", json!(true)),
            ("deleted", json!(true)),
        ] {
            let mut node = raw_node(3, 3);
            node[field] = value;
            assert_eq!(rebased_for(node, dependency()), None, "{field}");
        }
        let mut other = current(raw_node(3, 3), dependency());
        other.revision.task_id = uid(9);
        assert_eq!(rebased(&pinned(), &snapshot(), &other), None);
        let mut truncated = current(raw_node(3, 3), dependency());
        truncated.truncated = true;
        assert_eq!(rebased(&pinned(), &snapshot(), &truncated), None);
        // No retained projection of the task: nothing to compare with.
        let mut empty = snapshot();
        empty["nodes"] = json!([]);
        let read = current(raw_node(3, 3), dependency());
        assert_eq!(rebased(&pinned(), &empty, &read), None);
    }
}
