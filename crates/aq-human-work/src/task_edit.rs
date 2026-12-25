//! Version-bound task field changes. The owner of the Graph mutation supplies the current node.
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;
use uuid::Uuid;

fn text(v: &str, min: usize, max: usize) -> bool {
    v.len() >= min && v.len() <= max && !v.contains('\0')
}
fn labels(v: &Option<Vec<String>>) -> bool {
    v.as_ref().is_none_or(|l| {
        l.len() <= 16
            && l.iter().all(|s| text(s, 1, 128) && !s.trim().is_empty())
            && l.iter().collect::<BTreeSet<_>>().len() == l.len()
    })
}
fn put(patch: &mut serde_json::Map<String, Value>, key: &str, value: Option<impl Serialize>) {
    if let Some(v) = value {
        patch.insert(key.into(), json!(v));
    }
}

#[derive(Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TaskEdit {
    pub operation_id: Uuid,
    pub project_id: Uuid,
    #[schemars(regex(pattern = "^[1-9][0-9]{0,18}$"))]
    pub expected_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1, max = 512))]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(max = 32768))]
    pub body: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(max = 8192))]
    pub acceptance_criteria: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(max = 16))]
    pub labels: Option<Vec<String>>,
    /// Absent leaves the estimate intact. Null removes it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present_points"
    )]
    #[schemars(range(min = 1, max = 1000))]
    pub story_points: Option<Option<u16>>,
}

fn present_points<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<Option<u16>>, D::Error> {
    Option::deserialize(deserializer).map(Some)
}

impl TaskEdit {
    pub fn valid(&self) -> bool {
        self.has_changes()
            && self.valid_text()
            && labels(&self.labels)
            && self
                .story_points
                .flatten()
                .is_none_or(|n| (1..=super::MAX_STORY_POINTS).contains(&n))
    }
    fn has_changes(&self) -> bool {
        self.title.is_some()
            || self.body.is_some()
            || self.acceptance_criteria.is_some()
            || self.labels.is_some()
            || self.story_points.is_some()
    }
    fn valid_text(&self) -> bool {
        self.title
            .as_deref()
            .is_none_or(|t| text(t, 1, 512) && !t.trim().is_empty())
            && self.body.as_deref().is_none_or(|t| text(t, 0, 32768))
            && self
                .acceptance_criteria
                .as_deref()
                .is_none_or(|t| text(t, 0, 8192))
    }
    pub fn patch(&self, node: &Value) -> Option<Map<String, Value>> {
        let mut patch = serde_json::Map::new();
        put(&mut patch, "title", self.title.as_ref());
        put(&mut patch, "body", self.body.as_ref());
        put(
            &mut patch,
            "acceptance_criteria",
            self.acceptance_criteria.as_ref(),
        );
        put(&mut patch, "labels", self.labels.as_ref());
        if let Some(points) = self.story_points {
            // Graph replaces the metadata object on update.
            let mut metadata = node["metadata"].as_object().cloned()?;
            if let Some(points) = points {
                metadata.insert(super::STORY_POINTS_KEY.into(), json!(points));
            } else {
                metadata.remove(super::STORY_POINTS_KEY);
            }
            patch.insert("metadata".into(), Value::Object(metadata));
        }
        aq_playbook_domain::host9::mark_changed_route_inputs(node, &mut patch);
        Some(patch)
    }
}

#[derive(Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TaskReprioritize {
    pub operation_id: Uuid,
    pub project_id: Uuid,
    #[schemars(regex(pattern = "^[1-9][0-9]{0,18}$"))]
    pub expected_version: String,
    /// Stored as Graph metadata `aq:priority`; the scheduler sorts descending.
    #[schemars(range(min = -1_000_000, max = 1_000_000))]
    pub priority: i64,
}
impl TaskReprioritize {
    pub fn valid(&self) -> bool {
        (-1_000_000..=1_000_000).contains(&self.priority)
    }
    pub fn patch(&self, node: &Value) -> Option<Map<String, Value>> {
        // A Graph metadata patch replaces the object; keep every other key.
        let mut metadata = node["metadata"].as_object()?.clone();
        metadata.insert("aq:priority".into(), json!(self.priority));
        let mut patch = serde_json::Map::new();
        patch.insert("metadata".into(), Value::Object(metadata));
        Some(patch)
    }
}

#[derive(Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DependencyAdd {
    pub operation_id: Uuid,
    pub project_id: Uuid,
    #[schemars(regex(pattern = "^[1-9][0-9]{0,18}$"))]
    pub expected_version: String,
    /// The task that must finish first: `blocker blocks subject`.
    pub blocker_id: Uuid,
    /// What the task consumes from the blocker. Omitted means ordering only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1, max = 4096))]
    pub why: Option<String>,
    /// Make the subject, held at a limit an owner retry overrides, wait for the blocker instead:
    /// after the edge is added, the hold's override is recorded, and the task is replaced once
    /// the blocker completes. A task without such a hold is refused and no edge is added.
    #[serde(default)]
    pub resume_held: bool,
}

#[derive(Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TaskRoleSet {
    pub operation_id: Uuid,
    pub project_id: Uuid,
    #[schemars(regex(pattern = "^[1-9][0-9]{0,18}$"))]
    pub expected_version: String,
    /// The role the task names, stored as Graph metadata `aq:role`; it must
    /// exist. Null or absent clears it: the project's default role applies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1, max = 128))]
    pub role: Option<String>,
}

#[derive(Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TaskRouteSet {
    pub operation_id: Uuid,
    pub project_id: Uuid,
    #[schemars(regex(pattern = "^[1-9][0-9]{0,18}$"))]
    pub expected_version: String,
    /// `<parent>-<effort>`, for example `standard-high`.
    #[schemars(regex(pattern = "^(simple|standard|complex|deep)-(low|medium|high|max)$"))]
    pub class: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(max = 16))]
    pub harnesses: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(max = 16))]
    pub providers: Option<Vec<String>>,
}

#[derive(Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TaskRouteClear {
    pub operation_id: Uuid,
    pub project_id: Uuid,
    #[schemars(regex(pattern = "^[1-9][0-9]{0,18}$"))]
    pub expected_version: String,
}

#[derive(Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DependencyRemove {
    pub operation_id: Uuid,
    pub project_id: Uuid,
    #[schemars(regex(pattern = "^[1-9][0-9]{0,18}$"))]
    pub expected_version: String,
    pub edge_id: Uuid,
    #[schemars(regex(pattern = "^[1-9][0-9]{0,18}$"))]
    pub edge_version: String,
    /// An agent finding to record in the Graph history as the reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finding_id: Option<Uuid>,
    /// Replace the edge atomically with a new why, keeping both endpoints.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1, max = 4096))]
    pub replacement_why: Option<String>,
}

/// `task.parent.set`: set, replace or clear the parent of an existing task.
#[derive(Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TaskParentSet {
    pub operation_id: Uuid,
    pub project_id: Uuid,
    #[schemars(regex(pattern = "^[1-9][0-9]{0,18}$"))]
    pub expected_version: String,
    /// The new parent: a live, unretired, open task of the same project that
    /// is neither the task nor one of its descendants. Null or absent clears
    /// the parent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<Uuid>,
}

impl TaskParentSet {
    pub fn valid(&self) -> bool {
        self.parent_id.is_none_or(|id| !id.is_nil())
    }
    /// Graph's own parent assignment: one atomic membership change that
    /// removes any current parent edge and adds the new one.
    pub fn operation(&self, task: Uuid, version: u64) -> Value {
        json!({"op":"set_parent","id":task,"expected_version":version,"parent_id":self.parent_id})
    }
    /// Why the change is refused, as a reason code, from the subject `task`
    /// node, the parent's node read (None when Graph has no such record) and
    /// the parent's incoming Context (its ancestry). An incomplete ancestry
    /// leaves the cycle check to Graph, which refuses cycles itself.
    pub fn refusal(
        &self,
        (workspace, task): (Uuid, &Value),
        parent: Option<&Value>,
        ancestry: Option<&Value>,
    ) -> Option<&'static str> {
        let project = json!(self.project_id);
        if task["metadata"]["aq:project_id"] != project {
            return Some("task_not_in_project");
        }
        let id = self.parent_id?;
        if task["id"] == json!(id) {
            return Some("parent_is_task");
        }
        let Some(parent) = parent.filter(|p| {
            p["id"] == json!(id)
                && p["workspace_id"] == json!(workspace)
                && p["kind"] == "task"
                && p["metadata"]["aq:project_id"] == project
        }) else {
            return Some("parent_not_in_project");
        };
        if parent["deleted"] != false {
            return Some("parent_deleted");
        }
        if parent["retired"] != false {
            return Some("parent_retired");
        }
        if matches!(
            parent["task_state"].as_str(),
            Some("completed" | "canceled")
        ) {
            return Some("parent_closed");
        }
        let task = task["id"].as_str().and_then(|t| t.parse().ok())?;
        ancestry
            .is_some_and(|c| ancestors(c, id).contains(&task))
            .then_some("parent_cycle")
    }
}

/// The ancestors of `id`, nearest first, along the live `parent-child`
/// edges of a Context (a forest: one parent per child).
pub fn ancestors(context: &Value, id: Uuid) -> Vec<Uuid> {
    let edges: Vec<&Value> = (context["edges"].as_array().into_iter().flatten())
        .filter(|e| e["edge_type"] == "parent-child" && e["deleted"] == false)
        .collect();
    let mut out = Vec::new();
    let mut current = id;
    while let Some(parent) = edges
        .iter()
        .find(|e| e["target"] == json!(current))
        .and_then(|e| e["source"].as_str()?.parse::<Uuid>().ok())
    {
        if parent == id || out.contains(&parent) || out.len() >= edges.len() {
            break;
        }
        out.push(parent);
        current = parent;
    }
    out
}

#[cfg(test)]
mod routing_edit_tests {
    use super::*;

    #[test]
    fn edit_only_invalidates_a_replaceable_route_when_routing_facts_change() {
        let id = Uuid::new_v4();
        let route = json!({"c":"standard-high","l":null,"i":"any","s":"router","n":1});
        let body = "a".repeat(8192);
        let node =
            json!({"title":"Task","body":body,"metadata":{"aq:priority":7,"aq:route":route}});
        let apply = |node: &Value, changes: Value| {
            let mut request = json!({"operation_id":id,"project_id":id,"expected_version":"3"});
            request
                .as_object_mut()
                .unwrap()
                .extend(changes.as_object().unwrap().clone());
            let edit: TaskEdit = serde_json::from_value(request).unwrap();
            assert!(edit.valid());
            edit.patch(node).unwrap()
        };
        for changes in [
            json!({"title":"Task","body":format!("{body}more")}),
            json!({"acceptance_criteria":"check","labels":["worker"]}),
        ] {
            assert!(!apply(&node, changes).contains_key("metadata"));
        }
        let changed = apply(
            &node,
            json!({"body":"Work in the checkout","story_points":13}),
        );
        let metadata = &changed["metadata"];
        assert_eq!(metadata["aq:story_points"], 13);
        assert_eq!(metadata["aq:priority"], 7);
        assert_eq!(metadata["aq:route"]["input_changed"], true);
        assert_eq!(
            apply(&node, json!({"title":"New title"}))["metadata"]["aq:route"]["input_changed"],
            true
        );
        let mut owner = node.clone();
        owner["metadata"]["aq:route"]["s"] = json!("owner");
        assert!(!apply(&owner, json!({"body":"Edited"})).contains_key("metadata"));
    }
}

#[cfg(test)]
mod story_points_tests {
    use super::*;

    #[test]
    fn story_points_matches_the_dashboard_action_contract() {
        let generated = serde_json::to_value(schemars::schema_for!(TaskEdit)).unwrap();
        let published: Value = serde_json::from_str(include_str!(
            "../../../protocol/dashboard-actions/v1/schema.json"
        ))
        .unwrap();
        let payload = published["$defs"]["ActionRequest"]["oneOf"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["properties"]["kind"]["const"] == "task.edit")
            .unwrap()["properties"]["payload"]
            .clone();
        assert_eq!(payload["properties"], generated["properties"]);
        assert_eq!(payload["required"], generated["required"]);
    }

    #[test]
    fn story_points_edit_preserves_metadata_and_distinguishes_missing_from_null() {
        let id = Uuid::new_v4();
        let input =
            json!({"operation_id":id,"project_id":id,"expected_version":"5","title":"Task"});
        let node = json!({"metadata":{"aq:priority":7,"aq:story_points":3}});
        for (points, expected) in [
            (Some(json!(8)), json!({"aq:priority":7,"aq:story_points":8})),
            (Some(Value::Null), json!({"aq:priority":7})),
            (None, Value::Null),
        ] {
            let mut request = input.clone();
            if let Some(points) = points {
                request["story_points"] = points;
            }
            let edit: TaskEdit = serde_json::from_value(request).unwrap();
            assert!(edit.valid());
            assert_eq!(
                edit.patch(&node)
                    .unwrap()
                    .get("metadata")
                    .cloned()
                    .unwrap_or_default(),
                expected
            );
        }
        let mut invalid = input;
        invalid["story_points"] = json!(1001);
        assert!(!serde_json::from_value::<TaskEdit>(invalid).unwrap().valid());
    }
}

#[cfg(test)]
mod parent_tests {
    use super::*;

    fn task(id: Uuid, workspace: Uuid, project: Uuid) -> Value {
        json!({"id":id,"workspace_id":workspace,"kind":"task","task_state":"draft","deleted":false,
            "retired":false,"metadata":{"aq:project_id":project}})
    }
    fn child(parent: Uuid, child: Uuid) -> Value {
        json!({"id":Uuid::new_v4(),"edge_type":"parent-child","source":parent,"target":child,"deleted":false})
    }
    fn set(project: Uuid, parent: Option<Uuid>) -> TaskParentSet {
        TaskParentSet {
            operation_id: Uuid::new_v4(),
            project_id: project,
            expected_version: "3".into(),
            parent_id: parent,
        }
    }

    #[test]
    fn parent_set_names_each_refusal() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let [t, p, grandchild, other] = std::array::from_fn(|_| Uuid::new_v4());
        let subject = task(t, workspace, project);
        let parent = task(p, workspace, project);
        let none = json!({"edges":[]});
        let refusal = |parent_id: Option<Uuid>, node: Option<&Value>, ancestry: &Value| {
            set(project, parent_id).refusal((workspace, &subject), node, Some(ancestry))
        };
        assert_eq!(refusal(Some(p), Some(&parent), &none), None);
        assert_eq!(refusal(None, None, &none), None);
        assert_eq!(
            refusal(Some(t), Some(&subject), &none),
            Some("parent_is_task")
        );
        assert_eq!(refusal(Some(p), None, &none), Some("parent_not_in_project"));
        let elsewhere = task(p, workspace, Uuid::new_v4());
        assert_eq!(
            refusal(Some(p), Some(&elsewhere), &none),
            Some("parent_not_in_project")
        );
        let other_workspace = task(p, Uuid::new_v4(), project);
        assert_eq!(
            refusal(Some(p), Some(&other_workspace), &none),
            Some("parent_not_in_project")
        );
        let mut knowledge = parent.clone();
        knowledge["kind"] = json!("knowledge");
        assert_eq!(
            refusal(Some(p), Some(&knowledge), &none),
            Some("parent_not_in_project")
        );
        for (key, value, code) in [
            ("deleted", json!(true), "parent_deleted"),
            ("retired", json!(true), "parent_retired"),
            ("task_state", json!("completed"), "parent_closed"),
            ("task_state", json!("canceled"), "parent_closed"),
        ] {
            let mut changed = parent.clone();
            changed[key] = value;
            assert_eq!(refusal(Some(p), Some(&changed), &none), Some(code), "{key}");
        }
        // The new parent is a grandchild of the task.
        let ancestry = json!({"edges":[child(t, other), child(other, p), child(p, grandchild)]});
        assert_eq!(ancestors(&ancestry, p), vec![other, t]);
        assert_eq!(
            refusal(Some(p), Some(&parent), &ancestry),
            Some("parent_cycle")
        );
        // A removed edge is not ancestry.
        let mut removed = ancestry.clone();
        removed["edges"][0]["deleted"] = json!(true);
        assert_eq!(refusal(Some(p), Some(&parent), &removed), None);
        // A subject of another project is refused, also for a clear.
        let foreign = task(t, workspace, Uuid::new_v4());
        assert_eq!(
            set(project, None).refusal((workspace, &foreign), None, None),
            Some("task_not_in_project")
        );
    }

    #[test]
    fn parent_set_is_one_graph_parent_assignment() {
        let (t, p) = (Uuid::new_v4(), Uuid::new_v4());
        let project = Uuid::new_v4();
        assert_eq!(
            set(project, Some(p)).operation(t, 4),
            json!({"op":"set_parent","id":t,"expected_version":4,"parent_id":p})
        );
        assert_eq!(
            set(project, None).operation(t, 4),
            json!({"op":"set_parent","id":t,"expected_version":4,"parent_id":null})
        );
        assert!(!set(project, Some(Uuid::nil())).valid());
        let parsed: TaskParentSet = serde_json::from_value(
            json!({"operation_id":t,"project_id":project,"expected_version":"4","parent_id":null}),
        )
        .unwrap();
        assert!(parsed.valid() && parsed.parent_id.is_none());
    }
}
