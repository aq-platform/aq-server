//! Build one workflow. Cross-playbook links use library IDs, never a mutable
//! "latest" artifact in place of the selected compile's dependency.
use super::*;
use crate::model::explain;

type Names = BTreeMap<String, String>;
type Library = BTreeMap<String, (String, String)>;

pub(super) async fn build(pool: &PgPool, digest: &str, access: Access) -> Result<Bytes> {
    let (value, markdown): (Value, Option<String>) = sqlx::query_as(
        "SELECT r.artifact,COALESCE(r.markdown,parent.markdown,r.description)
         FROM playbook_authoring_runs r
         LEFT JOIN playbook_authoring_runs parent ON parent.id=r.parent_run_id
         WHERE r.artifact_digest=$1 AND r.artifact IS NOT NULL ORDER BY r.id DESC LIMIT 1",
    )
    .bind(digest)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| Error::NotFound("There is no compiled graph".into()))?;
    let artifact: Artifact = serde_json::from_value(value).map_err(|_| Error::Corrupt)?;
    let mut dependencies = explain::Dependencies::new();
    let mut library = Library::new();
    if !artifact.content.dependencies.is_empty() {
        let deps = &artifact.content.dependencies;
        let rows: Vec<(String, String, String, Option<Value>)> = sqlx::query_as(
            "SELECT s.binding,s.id,COALESCE(s.name,s.id),saved.artifact
             FROM unnest($1::text[], $2::text[]) AS wanted(binding,digest)
             JOIN playbook_sources s ON s.binding=wanted.binding AND s.deleted_at_ms IS NULL
               AND (NOT $3 OR s.project_id IS NOT DISTINCT FROM $4::uuid)
             LEFT JOIN LATERAL (
               SELECT artifact FROM playbook_authoring_runs
               WHERE source_id=s.id AND artifact_digest=wanted.digest AND artifact IS NOT NULL
               ORDER BY id DESC LIMIT 1
             ) saved ON true",
        )
        .bind(deps.values().map(|d| d.binding.clone()).collect::<Vec<_>>())
        .bind(
            deps.values()
                .map(|d| d.artifact.clone())
                .collect::<Vec<_>>(),
        )
        .bind(access.0.is_some())
        .bind(access.project())
        .fetch_all(pool)
        .await?;
        for (binding, id, name, value) in rows {
            library.insert(binding, (id, name));
            if let Some(value) = value {
                let target: Artifact = serde_json::from_value(value).map_err(|_| Error::Corrupt)?;
                dependencies.insert(target.digest.clone(), target);
            }
        }
    }
    let projects: Vec<(String, String)> = sqlx::query_as(
        "SELECT project_id::text, binding->>'name' FROM project_execution_bindings
         WHERE binding->>'name' IS NOT NULL AND (NOT $1 OR project_id=$2::uuid)",
    )
    .bind(access.0.is_some())
    .bind(access.project())
    .fetch_all(pool)
    .await?;
    let graph = project(
        &artifact,
        markdown.as_deref(),
        &dependencies,
        &library,
        &projects.into_iter().collect(),
    );
    serde_json::to_vec(&graph)
        .map(Bytes::from)
        .map_err(|_| Error::Corrupt)
}

fn project(
    artifact: &Artifact,
    markdown: Option<&str>,
    dependencies: &explain::Dependencies,
    library: &Library,
    projects: &Names,
) -> explain::GraphDetail {
    let mut graph = explain::describe(artifact, dependencies);
    let source = &artifact.content.source;
    // Compiler line numbers include the three-line generated source header.
    let lines = markdown
        .filter(|md| crate::source::artifact_source_digest(&source.header, md) == source.digest)
        .map(|md| md.lines().collect::<Vec<_>>());
    let steps = &artifact.content.playbook.steps;
    let called = |op: &Operation| {
        let Operation::Call { dependency, .. } = op else {
            return None;
        };
        library.get(&artifact.content.dependencies.get(dependency)?.binding)
    };
    for step in &mut graph.steps {
        let page = explain::step_reference(&step.raw.op);
        let opening = page.split("\n## ").next().unwrap_or(page);
        step.reference.summary_markdown = opening
            .split("<!--")
            .next()
            .unwrap_or(opening)
            .trim()
            .to_owned();
        step.reference.url = format!(
            "https://github.com/aq-platform/aq-playbooks/blob/e8b8241f85b75f96251db3a7e8ed68ff84cf15a9/docs/steps/{}.md",
            step.kind
        );
        step.source = step.source.take().and_then(|mut loc| {
            loc.line = loc.line.checked_sub(3)?;
            loc.text = Some(
                lines
                    .as_ref()?
                    .get(loc.line.checked_sub(1)? as usize)?
                    .to_string(),
            );
            Some(loc)
        });
        let detail = &mut step.detail;
        match &step.raw.op {
            Operation::Invoke { command, .. } => detail["command"] = json!(command.name),
            Operation::Call { entry, .. } => {
                if let Some((id, name)) = called(&step.raw.op) {
                    detail["playbook_id"] = json!(id);
                    detail["playbook_name"] = json!(name);
                    step.title = format!("Call {name} / {entry}");
                }
            }
            Operation::Join { .. } => {
                if let Some(members) = detail["members"].as_array_mut() {
                    for member in members {
                        if let Some((id, _)) = member["written_by"]
                            .as_str()
                            .and_then(|s| steps.get(s))
                            .and_then(|step| called(&step.op))
                        {
                            member["playbook_id"] = json!(id);
                        }
                    }
                }
            }
            Operation::Wait { event, .. } => {
                detail["event"] = json!(event.as_ref().map(|e| &e.name));
                // The engine gives a formula per key. Preserve these alongside
                // the contract's single expression and all writer links.
                let fields = detail["correlation"].take();
                detail["correlation"] = correlation(&fields);
                detail["correlation_fields"] = fields;
            }
            Operation::ForEach { item, .. } => detail["bind"] = json!(item),
            Operation::Decide { .. } | Operation::Return { .. } => {}
        }
        label_formulas(detail, projects);
    }
    graph
}

fn correlation(fields: &Value) -> Value {
    let Some(fields) = fields.as_array().filter(|f| !f.is_empty()) else {
        return Value::Null;
    };
    let text = fields
        .iter()
        .map(|f| {
            format!(
                "{} = {}",
                f["name"],
                f["formula"]["text"].as_str().unwrap_or_default()
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    let combined = |key: &str| {
        fields
            .iter()
            .flat_map(|f| f["formula"][key].as_array().into_iter().flatten())
            .collect::<Vec<_>>()
    };
    json!({"text":text, "refs":combined("refs"), "names":combined("names"), "expr":combined_expr(fields)})
}

fn combined_expr(fields: &[Value]) -> Vec<&Value> {
    fields.iter().map(|f| &f["formula"]["expr"]).collect()
}

// Only enrich the formula projection. Never traverse or change the exact raw
// step or treat a literal object's keys as inspector metadata.
fn label_formulas(value: &mut Value, projects: &Names) {
    match value {
        Value::Object(fields)
            if fields.contains_key("expr")
                && fields.contains_key("refs")
                && fields.contains_key("names") =>
        {
            let mut ids = BTreeSet::new();
            collect_ids(&fields["expr"], projects, &mut ids);
            if let Some(names) = fields.get_mut("names").and_then(Value::as_array_mut) {
                for id in ids {
                    if !names.iter().any(|name| name["id"] == id) {
                        names.push(json!({"id": id, "name":projects[&id]}));
                    }
                }
            }
        }
        Value::Object(fields) => {
            for (key, child) in fields {
                if !matches!(
                    key.as_str(),
                    "predicate" | "collection" | "required" | "returns"
                ) {
                    label_formulas(child, projects);
                }
            }
        }
        Value::Array(items) => items
            .iter_mut()
            .for_each(|item| label_formulas(item, projects)),
        _ => {}
    }
}

fn collect_ids(value: &Value, projects: &Names, ids: &mut BTreeSet<String>) {
    match value {
        Value::String(id) if projects.contains_key(id) => {
            ids.insert(id.clone());
        }
        Value::Object(fields) => fields.values().for_each(|v| collect_ids(v, projects, ids)),
        Value::Array(items) => items.iter().for_each(|v| collect_ids(v, projects, ids)),
        _ => {}
    }
}
