//! Pure inspector projection. Source text and reference prose are filled by the host.
use crate::*;
use serde_json::json;
#[path = "formula.rs"]
mod formula;
use formula::formula;
pub use formula::{DisplayName, Formula, FormulaRef};

/// Shapes use the model's bounded JSON schema, without losing constraints.
pub type Shape = Schema;
/// Dependency artifacts indexed by digest (binding names are also accepted).
pub type Dependencies = BTreeMap<String, Artifact>;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GraphDetail {
    pub artifact: Hash,
    pub entries: BTreeMap<String, EntryPoint>,
    pub steps: Vec<StepDetail>,
    pub values: Vec<ValueDetail>,
    pub chains: Vec<Chain>,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StepDetail {
    pub id: String,
    pub kind: String,
    pub title: String,
    pub raw: Step,
    pub exits: Vec<Exit>,
    pub error_exit: Option<ErrorExit>,
    pub source: Option<Source>,
    pub reference: Reference,
    pub detail: Value,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Exit {
    pub label: String,
    pub when: String,
    pub to: Option<String>,
    pub ends_run: bool,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ErrorExit {
    pub to: String,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Source {
    pub line: u32,
    pub column: u32,
    pub text: Option<String>,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct Reference {
    pub summary_markdown: String,
    pub url: String,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ValueDetail {
    pub name: String,
    pub written_by: Vec<String>,
    pub read_by: Vec<Reader>,
    pub shape: Shape,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Reader {
    pub step_id: String,
    pub path: String,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Chain {
    pub label: String,
    pub member: String,
    pub steps: Vec<String>,
}

pub(super) fn binding(op: &Operation) -> Option<&str> {
    match op {
        Operation::Invoke { bind, .. }
        | Operation::Wait { bind, .. }
        | Operation::Call { bind, .. }
        | Operation::Join { bind, .. } => Some(bind),
        Operation::ForEach { item, .. } => Some(item),
        _ => None,
    }
}
fn dependency<'a>(a: &'a Artifact, deps: &'a Dependencies, name: &str) -> Option<&'a Artifact> {
    let d = a.content.dependencies.get(name)?;
    deps.get(&d.artifact).or_else(|| deps.get(name))
}
fn fields(a: &Artifact, expr: &Expr, required: Option<&Schema>) -> Value {
    let properties = match required {
        Some(Schema::Object { properties, .. }) => Some(properties),
        _ => None,
    };
    let expanded;
    let inputs = match expr {
        Expr::Object { fields } => Some(fields),
        Expr::Literal {
            value: Value::Object(values),
        } => {
            expanded = values
                .iter()
                .map(|(k, v)| (k.clone(), Expr::literal(v.clone())))
                .collect();
            Some(&expanded)
        }
        Expr::Ref { root, path } if properties.is_some() => {
            expanded = properties
                .unwrap()
                .keys()
                .map(|name| {
                    let mut path = path.clone();
                    path.push(name.clone());
                    (
                        name.clone(),
                        Expr::Ref {
                            root: root.clone(),
                            path,
                        },
                    )
                })
                .collect();
            Some(&expanded)
        }
        _ => None,
    };
    let fields: Vec<Value> = match inputs {
        Some(inputs) => inputs.iter().map(|(name, expr)| json!({
            "name": name, "formula": formula(a, expr), "required": properties.and_then(|p| p.get(name))
        })).collect(),
        None => vec![json!({"name": "$", "formula": formula(a, expr), "required": required})],
    };
    json!(fields)
}

/// Describes only captured data: no storage, environment, clock or network access.
/// Missing dependency artifacts fall back to their captured callable interfaces.
pub fn describe(artifact: &Artifact, dependencies: &Dependencies) -> GraphDetail {
    let a = artifact;
    let steps = a
        .content
        .playbook
        .steps
        .iter()
        .map(|(id, step)| describe_step(a, dependencies, id, step))
        .collect();
    GraphDetail {
        artifact: a.digest.clone(),
        entries: a.content.playbook.entries.clone(),
        steps,
        values: values(a),
        chains: chains(a),
    }
}
fn describe_step(a: &Artifact, dependencies: &Dependencies, id: &str, step: &Step) -> StepDetail {
    let mut detail = serde_json::to_value(&step.op).expect("operation is JSON");
    let kind = detail
        .as_object_mut()
        .unwrap()
        .remove("kind")
        .unwrap()
        .as_str()
        .unwrap()
        .to_owned();
    let mut title = kind.clone();
    match &step.op {
        Operation::Invoke { command, input, .. } => {
            title = command.name.clone();
            let contract = a.content.registry.commands.get(&command.name);
            detail["input"] = fields(a, input, contract.map(|c| &c.input));
            detail["input_expr"] = json!(formula(a, input));
            detail["answers"] = json!(
                contract
                    .map(|c| c.outcomes.keys().collect::<Vec<_>>())
                    .unwrap_or_default()
            );
        }
        Operation::Decide { predicate } => {
            detail["condition"] = json!(formula(a, predicate));
        }
        Operation::Wait {
            correlation,
            minimum_revision,
            ..
        } => {
            detail["correlation"] = json!(correlation.iter().map(|(name, expr)| json!({"name": name, "formula": formula(a, expr), "required": null})).collect::<Vec<_>>());
            detail["minimum_revision"] = json!(minimum_revision.as_ref().map(|e| formula(a, e)));
        }
        Operation::Call {
            dependency: name,
            entry,
            input,
            ..
        } => {
            let dep = a.content.dependencies.get(name);
            let called = dependency(a, dependencies, name);
            let interface = called
                .and_then(|d| d.content.playbook.entries.get(entry))
                .or_else(|| dep.and_then(|d| d.interfaces.get(entry)));
            detail["playbook_id"] = json!(
                called
                    .map(|d| &d.content.playbook.id)
                    .or_else(|| dep.map(|d| &d.artifact))
            );
            detail["playbook_name"] =
                json!(called.map(|d| &d.content.source.header.id).unwrap_or(name));
            detail["input"] = fields(a, input, interface.map(|e| &e.input));
            detail["input_expr"] = json!(formula(a, input));
            detail["outcomes"] = json!(interface.map(|e| e.outcomes.iter().map(|(name, returns)| json!({"name": name, "returns": returns, "exit": step.edges.get(name)})).collect::<Vec<_>>()).unwrap_or_default());
            title = format!(
                "Call {} / {entry}",
                detail["playbook_name"].as_str().unwrap_or(name)
            );
        }
        Operation::Join {
            members,
            member_keys,
            ..
        } => {
            detail["members"] = json!(members.iter().enumerate().map(|(i, expr)| {
                    let f = formula(a, expr);
                    let writers: Vec<_> = f.refs.iter().filter_map(|r| r.written_by.as_ref()).collect();
                    let writer = writers.first().copied();
                    let op = writer.and_then(|id| a.content.playbook.steps.get(id)).map(|s| &s.op);
                    let command = match op { Some(Operation::Invoke { command, .. }) => Some(&command.name), _ => None };
                    let playbook = match op { Some(Operation::Call { dependency: name, .. }) => dependency(a,dependencies,name).map(|d| &d.content.playbook.id).or_else(|| a.content.dependencies.get(name).map(|d| &d.artifact)), _ => None };
                    json!({"key": member_keys.get(i), "value": f.text, "written_by": writer, "command": command, "playbook_id": playbook, "formula": f})
                }).collect::<Vec<_>>());
        }
        Operation::ForEach {
            collection,
            body,
            next,
            ..
        } => {
            detail["items"] = json!(formula(a, collection));
            let mut ids = vec![];
            let mut pending = vec![body.clone()];
            let mut seen = BTreeSet::new();
            while let Some(id) = pending.pop() {
                if id == *next || !seen.insert(id.clone()) {
                    continue;
                }
                if let Some(s) = a.content.playbook.steps.get(&id) {
                    pending.extend(crate::children(s).into_iter().map(str::to_owned).rev());
                }
                ids.push(id);
            }
            detail["body"] = json!(ids);
            detail["bind"] = Value::Null;
        }
        Operation::Return { outcome, output } => {
            title = format!("Return {outcome}");
            detail["output"] = json!(formula(a, output));
        }
    }
    let mut exits: Vec<_> = step
        .edges
        .iter()
        .map(|(label, to)| Exit {
            label: label.clone(),
            when: exit_when(&step.op, label),
            to: Some(to.clone()),
            ends_run: false,
        })
        .collect();
    if let Operation::Return { outcome, .. } = &step.op {
        exits.push(Exit {
            label: outcome.clone(),
            when: format!("Return {outcome}"),
            to: None,
            ends_run: true,
        });
    }
    StepDetail {
        id: id.to_owned(),
        kind,
        title,
        raw: step.clone(),
        exits,
        error_exit: step
            .on_error
            .as_ref()
            .map(|to| ErrorExit { to: to.clone() }),
        source: a
            .content
            .source_map
            .get(&format!("steps.{id}"))
            .or_else(|| a.content.source_map.get(id))
            .map(|s| Source {
                line: s.line,
                column: s.column,
                text: None,
            }),
        reference: Reference::default(),
        detail,
    }
}

fn exit_when(op: &Operation, label: &str) -> String {
    match (op, label) {
        (Operation::Decide { .. }, "true") => "The condition is true".into(),
        (Operation::Decide { .. }, "false") => "The condition is false".into(),
        (Operation::Decide { .. }, "unknown") => {
            "The condition is unknown when a value it reads is missing or unknown".into()
        }
        (
            Operation::Join {
                mode: JoinMode::All,
                ..
            },
            "no_match",
        ) => "All members have completed and at least one has no accepted outcome".into(),
        (Operation::Join { .. }, "no_match") => {
            "All members have completed and none has an accepted outcome".into()
        }
        (Operation::Wait { .. }, "received") => {
            "An event matches the correlation and minimum revision".into()
        }
        (Operation::Call { .. }, "started") => "The called playbook has started".into(),
        (
            Operation::Join {
                mode: JoinMode::All,
                ..
            },
            "completed",
        ) => "All members have accepted outcomes".into(),
        (
            Operation::Join {
                mode: JoinMode::AnyAccepted,
                ..
            },
            "completed",
        ) => "A member has an accepted outcome".into(),
        (
            Operation::Join {
                mode: JoinMode::AnyCompletion,
                ..
            },
            "completed",
        ) => "A member has completed".into(),
        (_, "timeout") => "The deadline expires".into(),
        _ => format!("The step reports {label}"),
    }
}
fn values(a: &Artifact) -> Vec<ValueDetail> {
    let mut shapes = BTreeMap::new();
    if let Some(s) = union_schemas(a.content.playbook.entries.values().map(|e| &e.input)) {
        shapes.insert("input".into(), s);
    }
    let defs: serde_json::Map<_, _> = a
        .content
        .definitions
        .iter()
        .map(|(k, d)| (k.clone(), d.value.clone()))
        .collect();
    if let Ok(s) = literal_schema(&Value::Object(defs)) {
        shapes.insert("definitions".into(), s);
    }
    // Resolve iteration items and joins after their producers, independent of ID ordering.
    for _ in 0..=a.content.playbook.steps.len() {
        let mut produced: BTreeMap<String, Vec<Schema>> = BTreeMap::new();
        let mut roots = shapes.clone();
        roots.insert(
            "vars".into(),
            Schema::Object {
                properties: shapes.clone(),
                required: BTreeSet::new(),
            },
        );
        for step in a.content.playbook.steps.values() {
            let shape = match &step.op {
                Operation::Invoke { command, .. } => a
                    .content
                    .registry
                    .commands
                    .get(&command.name)
                    .and_then(|c| union_schemas(c.outcomes.values())),
                Operation::Wait { event, .. } => event
                    .as_ref()
                    .and_then(|e| a.content.registry.events.get(&e.name))
                    .map(|e| e.payload.clone()),
                Operation::Call {
                    dependency,
                    entry,
                    mode: CallMode::Wait,
                    ..
                } => a
                    .content
                    .dependencies
                    .get(dependency)
                    .and_then(|d| d.interfaces.get(entry))
                    .and_then(|e| union_schemas(e.outcomes.values())),
                Operation::Call { .. } => Some(Schema::object(BTreeMap::from([(
                    "child".into(),
                    Schema::string(128),
                )]))),
                Operation::Join { .. } => a.content.join_schema(step, false).ok().flatten(),
                Operation::ForEach { collection, .. } => {
                    match infer_expr(collection, &roots, 0, "").ok() {
                        Some(Schema::Array { items, .. }) => Some(*items),
                        _ => None,
                    }
                }
                _ => None,
            };
            if let (Some(name), Some(s)) = (binding(&step.op), shape) {
                produced.entry(name.into()).or_default().push(s);
            }
        }
        let old = shapes.clone();
        for (name, variants) in produced {
            if let Some(shape) = union_schemas(variants.iter()) {
                shapes.insert(name, shape);
            }
        }
        if old == shapes {
            break;
        }
    }
    let mut result: BTreeMap<String, ValueDetail> = shapes
        .into_iter()
        .map(|(name, shape)| {
            (
                name.clone(),
                ValueDetail {
                    name,
                    shape,
                    written_by: vec![],
                    read_by: vec![],
                },
            )
        })
        .collect();
    for (id, step) in &a.content.playbook.steps {
        if let Some(name) = binding(&step.op) {
            result
                .entry(name.into())
                .or_insert_with(|| ValueDetail {
                    name: name.into(),
                    shape: no_type(),
                    written_by: vec![],
                    read_by: vec![],
                })
                .written_by
                .push(id.clone());
        }
        for (path, expr) in step.op.expressions() {
            for (name, path) in formula::reads(a, expr, &path) {
                let value = result.entry(name.clone()).or_insert_with(|| ValueDetail {
                    name: name.clone(),
                    shape: no_type(),
                    written_by: vec![],
                    read_by: vec![],
                });
                let reader = Reader {
                    step_id: id.clone(),
                    path,
                };
                if !value.read_by.contains(&reader) {
                    value.read_by.push(reader);
                }
            }
        }
    }
    result.into_values().collect()
}
fn chains(a: &Artifact) -> Vec<Chain> {
    let joins: BTreeMap<_, _> = a
        .content
        .playbook
        .steps
        .iter()
        .filter_map(|(id, s)| match &s.op {
            Operation::Join { members, .. } => Some((id, members)),
            _ => None,
        })
        .collect();
    let members: BTreeSet<_> = joins
        .values()
        .flat_map(|members| members.iter())
        .map(|e| serde_json::to_string(e).expect("expression is JSON"))
        .collect();
    let mut result = vec![];
    for member in members {
        let expr: Expr = serde_json::from_str(&member).expect("serialized expression");
        let mut links = BTreeMap::new();
        for (id, members) in &joins {
            if !members.contains(&expr) {
                continue;
            }
            if let Some(next) = a.content.playbook.steps[*id].edges.get("no_match")
                && joins.get(next).is_some_and(|other| other.contains(&expr))
            {
                links.insert((*id).clone(), next.clone());
            }
        }
        let targets: BTreeSet<_> = links.values().cloned().collect();
        let starts: Vec<_> = links
            .keys()
            .filter(|id| !targets.contains(*id))
            .chain(links.keys().filter(|id| targets.contains(*id)))
            .cloned()
            .collect();
        let mut seen = BTreeSet::new();
        for start in starts {
            if seen.contains(&start) {
                continue;
            }
            let mut steps = vec![];
            let mut current = start.clone();
            while seen.insert(current.clone()) {
                steps.push(current.clone());
                let Some(next) = links.get(&current) else {
                    break;
                };
                current = next.clone();
            }
            if steps.len() > 1 {
                let member = formula(a, &expr).text;
                result.push(Chain {
                    label: member.clone(),
                    member,
                    steps,
                });
            }
        }
    }
    result
}
