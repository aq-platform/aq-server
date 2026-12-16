//! Playbooks view values (G11 X30-X33): definition name and version, the
//! pinned-versus-active comparison, the ordered public step graph and the
//! pending human decision. Pure; the reads are in aq-server.
use crate::{Error, Namespace, Result, step_inspection};
use aq_playbook_host::model::{Artifact, Operation, Playbook};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use uuid::Uuid;

/// X30/X31. `version` is AQ's per-name install ordinal ("1", "2", ...): the
/// engine has no definition version.
#[derive(Clone, Debug, Serialize, JsonSchema, PartialEq)]
pub struct DefinitionView {
    pub name: String,
    pub version: String,
    /// Whether a current activation of this definition name still selects the
    /// run's pinned artifact. Null when the current catalog could not be read
    /// in this observation (never guessed).
    pub pinned_is_active: Option<bool>,
    /// The activation new runs of this definition use: the pinned one when it
    /// is still active, otherwise the highest registered version.
    pub active: Option<ActiveDefinitionView>,
}
#[derive(Clone, Debug, Serialize, JsonSchema, PartialEq)]
pub struct ActiveDefinitionView {
    pub binding: String,
    pub artifact: String,
    pub version: String,
    pub activation_revision: String,
}
/// X33: the run's pending effect is a human `decision.request`.
#[derive(Clone, Debug, Serialize, JsonSchema, PartialEq)]
pub struct WaitingView {
    /// Always `decision` in this version.
    pub kind: String,
    pub intent: String,
    pub decision_id: Uuid,
    /// `pending`, `answered`, `expired` or `cancelled`; null if unrecorded.
    pub decision_state: Option<String>,
    pub related_task_ids: Vec<Uuid>,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Edge {
    pub label: String,
    pub to: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct StepNode {
    pub id: String,
    /// invoke, decide, wait, for_each, call, join or return.
    pub kind: String,
    /// Command (invoke) or event (wait) contract name, or `dependency/entry`
    /// (call). Never inputs, expressions or values.
    pub target: Option<String>,
    /// The sealed dependency artifact of a call step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_artifact: Option<String>,
    /// Labelled successors in label order.
    pub edges: Vec<Edge>,
    pub on_error: Option<String>,
}
/// Stored public graph of one artifact.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Graph {
    pub entries: BTreeMap<String, String>,
    pub steps: BTreeMap<String, StepNode>,
}

pub fn graph_for_storage(artifact: &Artifact) -> Result<Option<serde_json::Value>> {
    let mut graph = graph(&artifact.content.playbook);
    graph.attach_call_artifacts(artifact);
    let graph = serde_json::to_value(graph)?;
    Ok((serde_json::to_vec(&graph)?.len() <= 65536).then_some(graph))
}

impl Graph {
    pub fn attach_call_artifacts(&mut self, artifact: &Artifact) {
        for (id, step) in &artifact.content.playbook.steps {
            if let Operation::Call { dependency, .. } = &step.op
                && let Some(target) = artifact.content.dependencies.get(dependency)
                && let Some(node) = self.steps.get_mut(id)
                && node.kind == "call"
            {
                node.child_artifact = Some(target.artifact.clone());
            }
        }
    }
}

pub fn validate_artifact_id(artifact: &str) -> Result<()> {
    if artifact.strip_prefix("sha256:").is_some_and(|digest| {
        digest.len() == 64
            && digest
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    }) {
        Ok(())
    } else {
        Err(Error::Invalid)
    }
}

/// The outer option distinguishes a foreign or unknown artifact from an
/// installed artifact whose graph exceeded the storage budget.
pub async fn registered_graph<'e>(
    db: impl sqlx::PgExecutor<'e>,
    namespace: &Namespace,
    artifact: &str,
) -> Result<Option<Option<Graph>>> {
    let graph: Option<Option<serde_json::Value>> = sqlx::query_scalar("SELECT graph FROM playbook_definitions WHERE namespace_id=$1 AND generation=$2 AND artifact=$3")
        .bind(namespace.namespace_id)
        .bind(namespace.generation)
        .bind(artifact)
        .fetch_optional(db)
        .await?;
    graph
        .map(|graph| graph.map(serde_json::from_value).transpose())
        .transpose()
        .map_err(|_| Error::Unknown)
}

#[derive(Serialize)]
pub struct StepFact {
    label: &'static str,
    value: String,
}

/// Response-only presentation. Kept out of the stored graph and activation
/// identity, with the rich projection tied to the verified retained artifact.
#[derive(Default, Serialize)]
pub struct DefinitionDetails {
    #[serde(skip_serializing_if = "Option::is_none")]
    description_markdown: Option<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    step_facts: BTreeMap<String, Vec<StepFact>>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    step_inspection: BTreeMap<String, step_inspection::StepInspection>,
}

impl DefinitionDetails {
    pub fn new(
        registered: Option<&Graph>,
        authored: Option<&Artifact>,
        description_markdown: Option<String>,
    ) -> Self {
        let mut details = Self {
            description_markdown,
            ..Self::default()
        };
        if let Some((registered, artifact)) = registered.zip(authored) {
            let playbook = &artifact.content.playbook;
            details.step_facts = step_facts(playbook);
            let mut sealed = graph(playbook);
            let legacy_matches = registered == &sealed;
            sealed.attach_call_artifacts(artifact);
            if legacy_matches || registered == &sealed {
                details.step_inspection = step_inspection::project(&artifact.content, registered);
            }
        }
        details
    }
}

mod facts;
pub use facts::step_facts;

/// X32: steps reachable from the run's entry in breadth-first order from
/// `start` (successors by edge label, then `on_error`).
#[derive(Clone, Debug, Serialize, JsonSchema, PartialEq)]
pub struct StepTimeline {
    pub entry: String,
    pub start: String,
    pub steps: Vec<StepNode>,
}
pub fn graph(playbook: &Playbook) -> Graph {
    let steps = playbook
        .steps
        .iter()
        .map(|(id, step)| {
            let mut extra = Vec::new();
            let (kind, target) = match &step.op {
                Operation::Invoke { command, .. } => ("invoke", Some(command.name.clone())),
                Operation::Decide { .. } => ("decide", None),
                Operation::Wait { event, .. } => ("wait", event.as_ref().map(|e| e.name.clone())),
                Operation::ForEach { body, next, .. } => {
                    extra.push(("body", body.clone()));
                    extra.push(("next", next.clone()));
                    ("for_each", None)
                }
                Operation::Call {
                    dependency, entry, ..
                } => ("call", Some(format!("{dependency}/{entry}"))),
                Operation::Join { .. } => ("join", None),
                Operation::Return { .. } => ("return", None),
            };
            let mut edges = step
                .edges
                .iter()
                .map(|(label, to)| Edge {
                    label: label.clone(),
                    to: to.clone(),
                })
                .collect::<Vec<_>>();
            for (label, to) in extra {
                if !step.edges.contains_key(label) {
                    edges.push(Edge {
                        label: label.into(),
                        to,
                    });
                }
            }
            edges.sort_by(|a, b| a.label.cmp(&b.label));
            (
                id.clone(),
                StepNode {
                    id: id.clone(),
                    kind: kind.into(),
                    target,
                    child_artifact: None,
                    edges,
                    on_error: step.on_error.clone(),
                },
            )
        })
        .collect();
    Graph {
        entries: playbook
            .entries
            .iter()
            .map(|(name, entry)| (name.clone(), entry.start.clone()))
            .collect(),
        steps,
    }
}
pub fn ordered(graph: &Graph, entry: &str) -> Option<StepTimeline> {
    let start = graph.entries.get(entry)?;
    let mut seen = BTreeSet::new();
    let mut queue = VecDeque::from([start.clone()]);
    let mut steps = Vec::new();
    while let Some(id) = queue.pop_front() {
        if !seen.insert(id.clone()) {
            continue;
        }
        let Some(node) = graph.steps.get(&id) else {
            continue;
        };
        queue.extend(
            node.edges
                .iter()
                .map(|e| &e.to)
                .chain(node.on_error.iter())
                .filter(|next| !seen.contains(*next))
                .cloned(),
        );
        steps.push(node.clone());
    }
    Some(StepTimeline {
        entry: entry.into(),
        start: start.clone(),
        steps,
    })
}
/// The catalog fields needed to compare a run pin to the active version.
pub struct ActivationPin<'a> {
    pub binding: &'a str,
    pub artifact: &'a str,
    pub revision: &'a str,
}

pub fn definition_view<'a>(
    artifact: &str,
    binding: Option<&str>,
    name: &str,
    version: i64,
    activations: Option<impl Iterator<Item = ActivationPin<'a>>>,
    registry: &BTreeMap<String, (String, i64)>,
) -> DefinitionView {
    let known = activations.is_some();
    let active = activations
        .into_iter()
        .flatten()
        .filter_map(|a| {
            registry
                .get(a.artifact)
                .filter(|(n, _)| n == name)
                .map(|(_, v)| (a, *v))
        })
        .max_by(|(a, av), (b, bv)| {
            let own = |x: &ActivationPin<'_>| binding == Some(x.binding);
            (own(a), a.artifact == artifact, *av, b.binding).cmp(&(
                own(b),
                b.artifact == artifact,
                *bv,
                a.binding,
            ))
        })
        .map(|(a, v)| ActiveDefinitionView {
            binding: a.binding.into(),
            artifact: a.artifact.into(),
            version: v.to_string(),
            activation_revision: a.revision.into(),
        });
    DefinitionView {
        name: name.into(),
        version: version.to_string(),
        pinned_is_active: known.then(|| active.as_ref().is_some_and(|a| a.artifact == artifact)),
        active,
    }
}

#[derive(Serialize)]
pub struct DefinitionGraph {
    api_version: &'static str,
    namespace: crate::inspection::NamespaceView,
    artifact: String,
    graph: Option<Graph>,
    #[serde(flatten)]
    details: DefinitionDetails,
}

impl DefinitionGraph {
    pub fn new(
        namespace: &Namespace,
        artifact: String,
        graph: Option<Graph>,
        details: DefinitionDetails,
    ) -> Self {
        Self {
            api_version: "playbooks-definition-graph-1",
            namespace: namespace.into(),
            artifact,
            graph,
            details,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn definition_view_compares_the_run_pin_with_current_deployments() {
        let registry = BTreeMap::from([
            ("a1".into(), ("recovery".into(), 1)),
            ("a2".into(), ("recovery".into(), 2)),
            ("x".into(), ("other".into(), 7)),
        ]);
        let active = || ActivationPin {
            binding: "main",
            artifact: "a2",
            revision: "3",
        };
        let other = ActivationPin {
            binding: "other",
            artifact: "x",
            revision: "3",
        };
        let superseded = definition_view(
            "a1",
            None,
            "recovery",
            1,
            Some([active(), other].into_iter()),
            &registry,
        );
        assert_eq!(superseded.version, "1");
        assert_eq!(superseded.pinned_is_active, Some(false));
        let deployed = superseded.active.unwrap();
        assert_eq!(
            (deployed.artifact.as_str(), deployed.version.as_str()),
            ("a2", "2")
        );
        let current = definition_view(
            "a2",
            None,
            "recovery",
            2,
            Some(std::iter::once(active())),
            &registry,
        );
        assert_eq!(current.pinned_is_active, Some(true));
        let retired = definition_view(
            "a1",
            None,
            "recovery",
            1,
            Some(std::iter::empty()),
            &registry,
        );
        assert_eq!(
            (retired.pinned_is_active, retired.active),
            (Some(false), None)
        );
        let unknown = definition_view(
            "a1",
            None,
            "recovery",
            1,
            None::<std::iter::Empty<ActivationPin<'_>>>,
            &registry,
        );
        assert_eq!((unknown.pinned_is_active, unknown.active), (None, None));
    }

    fn node(id: &str, kind: &str, edges: &[(&str, &str)], on_error: Option<&str>) -> StepNode {
        StepNode {
            id: id.into(),
            kind: kind.into(),
            target: None,
            child_artifact: None,
            edges: edges
                .iter()
                .map(|(l, t)| Edge {
                    label: (*l).into(),
                    to: (*t).into(),
                })
                .collect(),
            on_error: on_error.map(Into::into),
        }
    }
    #[test]
    fn step_timeline_is_breadth_first_from_the_entry_and_skips_unreachable_steps() {
        let graph = Graph {
            entries: BTreeMap::from([
                ("main".into(), "plan".into()),
                ("other".into(), "orphan".into()),
            ]),
            steps: [
                node(
                    "plan",
                    "invoke",
                    &[("approved", "ship"), ("rejected", "stop")],
                    Some("recover"),
                ),
                node("ship", "invoke", &[("ok", "stop")], None),
                node("stop", "return", &[], None),
                node("recover", "wait", &[("done", "plan")], None),
                node("orphan", "return", &[], None),
            ]
            .into_iter()
            .map(|n| (n.id.clone(), n))
            .collect(),
        };
        let timeline = ordered(&graph, "main").unwrap();
        assert_eq!(timeline.start, "plan");
        assert_eq!(
            timeline
                .steps
                .iter()
                .map(|s| s.id.as_str())
                .collect::<Vec<_>>(),
            ["plan", "ship", "stop", "recover"]
        );
        assert!(ordered(&graph, "missing").is_none());
    }
}
