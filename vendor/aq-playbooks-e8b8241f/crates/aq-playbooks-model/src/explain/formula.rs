use super::*;
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Formula {
    pub text: String,
    pub refs: Vec<FormulaRef>,
    pub names: Vec<DisplayName>,
    pub expr: Expr,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FormulaRef {
    pub name: String,
    pub written_by: Option<String>,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DisplayName {
    pub id: String,
    pub name: String,
}

pub(super) fn formula(a: &Artifact, expr: &Expr) -> Formula {
    let mut refs = vec![];
    let text = render(a, expr, &mut refs, &BTreeSet::new());
    let mut names = vec![];
    let literals = serde_json::to_value(expr).expect("expression is JSON");
    for definition in a.content.definitions.values() {
        display_names(&definition.value, &literals, &mut names);
    }
    Formula {
        text,
        refs,
        names,
        expr: expr.clone(),
    }
}
fn display_names(value: &Value, expr: &Value, names: &mut Vec<DisplayName>) {
    match value {
        Value::Object(fields) => {
            if let (Some(Value::String(id)), Some(Value::String(name))) =
                (fields.get("id"), fields.get("name"))
            {
                let item = DisplayName {
                    id: id.clone(),
                    name: name.clone(),
                };
                if contains_literal(expr, id) && !names.contains(&item) {
                    names.push(item);
                }
            }
            for v in fields.values() {
                display_names(v, expr, names);
            }
        }
        Value::Array(items) => {
            for v in items {
                display_names(v, expr, names);
            }
        }
        _ => {}
    }
}
fn contains_literal(value: &Value, id: &str) -> bool {
    match value {
        Value::String(s) => s == id,
        Value::Object(o) => o.values().any(|v| contains_literal(v, id)),
        Value::Array(a) => a.iter().any(|v| contains_literal(v, id)),
        _ => false,
    }
}
fn render(a: &Artifact, e: &Expr, refs: &mut Vec<FormulaRef>, local: &BTreeSet<String>) -> String {
    match e {
        Expr::Literal { value } => value.to_string(),
        Expr::Ref { root, path } => {
            let name = if root == "vars" {
                path.first().unwrap_or(root)
            } else {
                root
            };
            if !local.contains(name) {
                let writers: Vec<_> = a
                    .content
                    .playbook
                    .steps
                    .iter()
                    .filter(|(_, s)| binding(&s.op) == Some(name))
                    .map(|(id, _)| id.clone())
                    .collect();
                if writers.is_empty() {
                    let r = FormulaRef {
                        name: name.clone(),
                        written_by: None,
                    };
                    if !refs.contains(&r) {
                        refs.push(r);
                    }
                } else {
                    for id in writers {
                        let r = FormulaRef {
                            name: name.clone(),
                            written_by: Some(id),
                        };
                        if !refs.contains(&r) {
                            refs.push(r);
                        }
                    }
                }
            }
            std::iter::once(root.as_str())
                .chain(path.iter().map(String::as_str))
                .collect::<Vec<_>>()
                .join(".")
        }
        Expr::Object { fields } => format!(
            "{{{}}}",
            fields
                .iter()
                .map(|(k, v)| format!("{}: {}", json!(k), render(a, v, refs, local)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Expr::Array { items } => format!(
            "[{}]",
            items
                .iter()
                .map(|v| render(a, v, refs, local))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Expr::Exists { value } => format!("exists({})", render(a, value, refs, local)),
        Expr::Not { value } => format!("not ({})", render(a, value, refs, local)),
        Expr::And { values } | Expr::Or { values } => {
            let op = if matches!(e, Expr::And { .. }) {
                " and "
            } else {
                " or "
            };
            format!(
                "({})",
                values
                    .iter()
                    .map(|v| render(a, v, refs, local))
                    .collect::<Vec<_>>()
                    .join(op)
            )
        }
        Expr::Eq { left, right } | Expr::Lt { left, right } => format!(
            "({} {} {})",
            render(a, left, refs, local),
            if matches!(e, Expr::Eq { .. }) {
                "equals"
            } else {
                "is less than"
            },
            render(a, right, refs, local)
        ),
        Expr::Contains { collection, value } => format!(
            "{} contains {}",
            render(a, collection, refs, local),
            render(a, value, refs, local)
        ),
        Expr::Map {
            collection,
            item,
            value,
            max_items,
        }
        | Expr::Filter {
            collection,
            item,
            predicate: value,
            max_items,
        } => {
            let collection = render(a, collection, refs, local);
            let mut nested = local.clone();
            nested.insert(item.clone());
            format!(
                "{} {collection} as {item}: {} (at most {max_items} items)",
                if matches!(e, Expr::Map { .. }) {
                    "map"
                } else {
                    "filter"
                },
                render(a, value, refs, &nested)
            )
        }
        Expr::Difference {
            left,
            right,
            identity,
            max_items,
        } => format!(
            "{} minus {} by {} (at most {max_items} items)",
            render(a, left, refs, local),
            render(a, right, refs, local),
            json!(identity)
        ),
        Expr::Lookup {
            key,
            cases,
            default,
        } => {
            let key = render(a, key, refs, local);
            let cases = cases
                .iter()
                .map(|c| format!("{} => {}", c.when, render(a, &c.then, refs, local)))
                .collect::<Vec<_>>()
                .join(", ");
            format!(
                "lookup {key}: {cases}; otherwise {}",
                render(a, default, refs, local)
            )
        }
        Expr::Let { bindings, body } => {
            let mut nested = local.clone();
            let mut text = vec![];
            for b in bindings {
                text.push(format!(
                    "{} = {}",
                    b.name,
                    render(a, &b.value, refs, &nested)
                ));
                nested.insert(b.name.clone());
            }
            format!(
                "let {}; in {}",
                text.join("; "),
                render(a, body, refs, &nested)
            )
        }
    }
}

pub(super) fn reads(a: &Artifact, expr: &Expr, path: &str) -> Vec<(String, String)> {
    let external: BTreeSet<_> = formula(a, expr).refs.into_iter().map(|r| r.name).collect();
    let mut result = vec![];
    read_paths(expr, path, &external, &mut result);
    result
}
fn read_paths(
    expr: &Expr,
    path: &str,
    external: &BTreeSet<String>,
    out: &mut Vec<(String, String)>,
) {
    let mut child =
        |e: &Expr, field: &str| read_paths(e, &crate::operand(path, expr, field), external, out);
    match expr {
        Expr::Literal { .. } => {}
        Expr::Ref { root, path: parts } => {
            let name = if root == "vars" {
                parts.first().unwrap_or(root)
            } else {
                root
            };
            if external.contains(name) {
                out.push((name.clone(), path.into()));
            }
        }
        Expr::Object { fields } => {
            for (k, e) in fields {
                child(e, &format!(".{k}"));
            }
        }
        Expr::Array { items } => {
            for (i, e) in items.iter().enumerate() {
                child(e, &format!("[{i}]"));
            }
        }
        Expr::Exists { value } | Expr::Not { value } => child(value, ".value"),
        Expr::And { values } | Expr::Or { values } => {
            for (i, e) in values.iter().enumerate() {
                child(e, &format!(".values[{i}]"));
            }
        }
        Expr::Eq { left, right }
        | Expr::Lt { left, right }
        | Expr::Difference { left, right, .. } => {
            child(left, ".left");
            child(right, ".right");
        }
        Expr::Contains { collection, value }
        | Expr::Map {
            collection, value, ..
        } => {
            child(collection, ".collection");
            child(value, ".value");
        }
        Expr::Filter {
            collection,
            predicate,
            ..
        } => {
            child(collection, ".collection");
            child(predicate, ".predicate");
        }
        Expr::Lookup {
            key,
            cases,
            default,
        } => {
            child(key, ".key");
            for (i, c) in cases.iter().enumerate() {
                child(&c.then, &format!(".cases[{i}].then"));
            }
            child(default, ".default");
        }
        Expr::Let { bindings, body } => {
            for (i, b) in bindings.iter().enumerate() {
                child(&b.value, &format!(".bindings[{i}].value"));
            }
            child(body, ".body");
        }
    }
}
