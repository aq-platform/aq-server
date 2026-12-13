//! Child playbooks: one workspace, one document, a parent playbook and the
//! playbooks it calls.
//!
//! The parent's draft is `draft.json` at the workspace root. Each child is
//! `children/<name>/draft.json`, where `<name>` is the callable name the
//! parent's `call` steps give as `dependency`. A child is filled from the
//! parent's document, catalog and facts, under a record derived from the
//! parent's ([`child_record`]): binding `<parent binding>.<name>`, the
//! parent's scope, commands, events, capabilities and callables, and no
//! triggers. A child runs under the parent's authority, so it can never need
//! more than the parent may use.
//!
//! Every child is sealed first; the parent is then filled with each sealed
//! child offered as a callable ([`callable`]), so no installed child artifact
//! is needed. How the parent calls a child is checked against the child's
//! interface, and a mismatch names the child and the call step
//! (`call_interface`). A workspace without `children/` checks and seals
//! exactly as a single draft does.
use super::*;

/// The directory of a workspace that holds its child playbooks.
pub const CHILDREN_DIR: &str = "children";

/// A child playbook's draft, as the agent wrote it.
#[derive(Debug, Clone, PartialEq)]
pub struct ChildDraft {
    /// The callable name the parent's `call` steps use.
    pub name: String,
    pub draft: Value,
}

/// A sealed child: its workspace (the parent's files with the child's record
/// and draft) and its artifact.
#[derive(Debug, Clone, PartialEq)]
pub struct SealedChild {
    pub name: String,
    pub workspace: Workspace,
    pub artifact: Artifact,
}

/// A parent and its children, sealed: `workspace` is the parent's with each
/// child offered as a callable, the one `artifact` was sealed from.
#[derive(Debug, Clone, PartialEq)]
pub struct SealedFamily {
    pub workspace: Workspace,
    pub artifact: Artifact,
    pub children: Vec<SealedChild>,
}

/// Where the faults of a family stand: a draft (the parent's or a child's)
/// that does not fill, or one that fills but does not validate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Filling,
    Validation,
}
impl Stage {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Filling => "filling",
            Self::Validation => "validation",
        }
    }
}

/// The path of a child's file, such as `children/land/draft.json`.
pub fn child_file(name: &str, file: &str) -> String {
    format!("{CHILDREN_DIR}/{name}/{file}")
}

/// A child's name is a callable name: ASCII letters, digits, `_` and `-`.
fn valid_child_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

/// Reads every `children/<name>/draft.json` of `dir`, by name; none when
/// the workspace has no `children/`. Reports every unreadable or malformed
/// child at once.
pub fn read_children(dir: &Path) -> Result<Vec<ChildDraft>, Vec<Diagnostic>> {
    let fault = |path: &str, message: String| Diagnostic::error("workspace_file", path, message);
    let root = dir.join(CHILDREN_DIR);
    let meta = match std::fs::symlink_metadata(&root) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(e) => {
            return Err(vec![fault(
                CHILDREN_DIR,
                format!("{CHILDREN_DIR}/: cannot be read ({e})."),
            )]);
        }
        Ok(meta) => meta,
    };
    if !meta.is_dir() {
        return Err(vec![fault(
            CHILDREN_DIR,
            format!(
                "{CHILDREN_DIR} is not a directory; put each child playbook in its own directory, {CHILDREN_DIR}/<name>/{DRAFT_FILE}."
            ),
        )]);
    }
    let unreadable = |e: std::io::Error| {
        vec![fault(
            CHILDREN_DIR,
            format!("{CHILDREN_DIR}/: cannot be read ({e})."),
        )]
    };
    let mut names = vec![];
    for entry in std::fs::read_dir(&root).map_err(unreadable)? {
        let entry = entry.map_err(unreadable)?;
        names.push(entry.file_name().to_string_lossy().to_string());
    }
    names.sort();
    let mut faults = vec![];
    let mut children = vec![];
    for name in names {
        let path = format!("{CHILDREN_DIR}/{name}");
        let child = root.join(&name);
        let is_dir = std::fs::symlink_metadata(&child).is_ok_and(|m| m.is_dir());
        if !is_dir {
            faults.push(fault(
                &path,
                format!(
                    "{path} is not a directory; {CHILDREN_DIR}/ holds only one directory per child playbook, {CHILDREN_DIR}/<name>/{DRAFT_FILE} with its cases/, and no links."
                ),
            ));
            continue;
        }
        if !valid_child_name(&name) {
            faults.push(Diagnostic::error(
                "child",
                &path,
                format!(
                    "{path}: {name:?} is not a child playbook name; name it as the parent's `call` steps do, with letters, digits, `_` and `-` only."
                ),
            ));
            continue;
        }
        let mut found = vec![];
        let draft = read_draft(&child, &mut found);
        faults.extend(found.into_iter().map(|d| in_child(&name, d)));
        if let Some(draft) = draft {
            children.push(ChildDraft { name, draft });
        }
    }
    if faults.is_empty() {
        Ok(children)
    } else {
        Err(faults)
    }
}

/// A diagnostic about a child's draft, placed in that child's directory.
/// The document, catalog and facts are the parent's, and keep their paths.
fn in_child(name: &str, mut d: Diagnostic) -> Diagnostic {
    if d.path == DRAFT_FILE || d.path.starts_with(&format!("{DRAFT_FILE}:")) {
        d.path = child_file(name, &d.path);
    }
    d
}

/// The record a child is filled under: the parent's, with the binding
/// `<parent binding>.<name>`.
pub fn child_record(parent: &SourceRecord, name: &str) -> SourceRecord {
    SourceRecord {
        id: format!("{}.{name}", parent.id),
        binding: format!("{}.{name}", parent.binding),
        ..parent.clone()
    }
}

/// A child's workspace: the parent's document, catalog and facts, the
/// child's record and the child's draft.
pub fn child_workspace(parent: &Workspace, child: &ChildDraft) -> Workspace {
    Workspace {
        markdown: parent.markdown.clone(),
        record: child_record(&parent.record, &child.name),
        catalog: parent.catalog.clone(),
        facts: parent.facts.clone(),
        draft: child.draft.clone(),
    }
}

/// A sealed playbook offered as a callable: its binding, interface,
/// capabilities and dependency closure, selected by binding from the
/// catalog with an empty allowlist.
pub fn callable(artifact: &Artifact) -> CallableDependency {
    let c = &artifact.content;
    CallableDependency {
        binding: c.playbook.id.clone(),
        selection: DependencySelection::Catalog {
            allowed_artifacts: BTreeSet::new(),
        },
        artifact: artifact.digest.clone(),
        interfaces: c.playbook.entries.clone(),
        capabilities: c.playbook.required_capabilities.clone(),
        scope: c.playbook.scope.clone(),
        dependencies: c
            .dependencies
            .values()
            .flat_map(|d| std::iter::once(d.artifact.clone()).chain(d.dependencies.clone()))
            .collect(),
    }
}

/// What a child's draft may not be, apart from what filling checks: it
/// carries its own `purpose`, starts no run on its own (no triggers), and
/// does not take the name of a playbook the record already offers.
fn child_faults(parent: &SourceRecord, child: &ChildDraft) -> Vec<Diagnostic> {
    let mut faults = vec![];
    let name = &child.name;
    let draft = child_file(name, DRAFT_FILE);
    let purpose = child.draft.get("purpose").and_then(Value::as_str);
    if purpose.is_none_or(|p| p.trim().is_empty()) {
        faults.push(Diagnostic::error(
            "child",
            &format!("{draft}:purpose"),
            format!(
                "{draft}: purpose: a child playbook carries a purpose line of its own: what this part of the document does, in one sentence."
            ),
        ));
    }
    if child
        .draft
        .get("triggers")
        .and_then(Value::as_array)
        .is_some_and(|t| !t.is_empty())
    {
        faults.push(Diagnostic::error(
            "child",
            &format!("{draft}:triggers"),
            format!(
                "{draft}: triggers: a child playbook starts only when its parent calls it; give it no triggers (`[]`) and start the run from the parent."
            ),
        ));
    }
    if parent.callables.contains_key(name) {
        faults.push(Diagnostic::error(
            "child",
            &child_file(name, ""),
            format!(
                "{CHILDREN_DIR}/{name}: {RECORD_FILE} already offers a playbook named {name:?}; give the child another name, and call it by that name."
            ),
        ));
    }
    faults
}

/// Each step of the parent's draft that calls a child, with the child's name.
fn child_calls<'a>(
    draft: &'a Value,
    children: &BTreeMap<String, CallableDependency>,
) -> Vec<(&'a str, &'a Value, String)> {
    let Some(steps) = draft.get("steps").and_then(Value::as_object) else {
        return vec![];
    };
    steps
        .iter()
        .filter_map(|(step, value)| {
            let op = value.get("op")?;
            if op.get("kind")?.as_str()? != "call" {
                return None;
            }
            let name = op.get("dependency")?.as_str()?;
            children
                .contains_key(name)
                .then(|| (step.as_str(), value, name.to_string()))
        })
        .collect()
}

/// How the parent calls each child, against the child's interface: the
/// entry must be one of the child's, and every edge an outcome the entry
/// can end with (or `failed` or `cancelled`). Each fault names the child and
/// the call step.
fn interface_faults(
    parent: &Value,
    children: &BTreeMap<String, CallableDependency>,
) -> Vec<Diagnostic> {
    let mut faults = vec![];
    for (step, value, name) in child_calls(parent, children) {
        let child = &children[&name];
        let file = child_file(&name, DRAFT_FILE);
        let entry = value["op"]
            .get("entry")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let Some(interface) = child.interfaces.get(entry) else {
            let path = format!("steps.{step}.op.entry");
            faults.push(Diagnostic::error(
                "call_interface",
                &at(DRAFT_FILE, &path),
                format!(
                    "{path}: step {step} calls the child playbook {name:?} ({file}) at entry {entry:?}, which that child does not have; its entries are: {}. Call one of them, or add the entry to the child.",
                    list(&child.interfaces.keys().cloned().collect())
                ),
            ));
            continue;
        };
        let outcomes: BTreeSet<String> = interface.outcomes.keys().cloned().collect();
        let edges = value
            .get("edges")
            .and_then(Value::as_object)
            .into_iter()
            .flat_map(|e| e.keys());
        for edge in edges {
            if outcomes.contains(edge) || edge == "failed" || edge == "cancelled" {
                continue;
            }
            let path = format!("steps.{step}.edges.{edge}");
            faults.push(Diagnostic::error(
                "call_interface",
                &at(DRAFT_FILE, &path),
                format!(
                    "{path}: step {step} calls the child playbook {name:?} ({file}), whose entry {entry:?} never ends with outcome {edge:?}; it ends with: {}, or `failed` and `cancelled` when its run ends without one. Remove the edge, or return that outcome from the child.",
                    list(&outcomes)
                ),
            ));
        }
    }
    faults
}

/// Names the child in every fault placed at a step of the parent that calls
/// it, such as a call input the child's entry does not accept.
fn name_children(
    parent: &Value,
    children: &BTreeMap<String, CallableDependency>,
    faults: Vec<Diagnostic>,
) -> Vec<Diagnostic> {
    let calls = child_calls(parent, children);
    faults
        .into_iter()
        .map(|mut d| {
            let at_step = calls.iter().find(|(step, _, _)| {
                let base = at(DRAFT_FILE, &format!("steps.{step}"));
                d.path == base || d.path.starts_with(&format!("{base}."))
            });
            if let Some((step, _, name)) = at_step {
                d.message = format!(
                    "{} (step {step} calls the child playbook {name:?}: check the call's entry, input and edges against the `entries` of {})",
                    d.message,
                    child_file(name, DRAFT_FILE)
                );
            }
            d
        })
        .collect()
}

/// Seals every child, then offers each to the parent as a callable. Returns
/// the parent's workspace with those callables and the sealed children, or
/// every fault of the children and of how the parent calls them.
fn seal_children(
    parent: &Workspace,
    drafts: &[ChildDraft],
) -> Result<(Workspace, Vec<SealedChild>), (Stage, Vec<Diagnostic>)> {
    let mut filling = vec![];
    let mut validation = vec![];
    let mut children = vec![];
    for child in drafts {
        let own = child_faults(&parent.record, child);
        if !own.is_empty() {
            filling.extend(own);
            continue;
        }
        let workspace = child_workspace(parent, child);
        match fill(&workspace) {
            Err(faults) => filling.extend(faults.into_iter().map(|d| in_child(&child.name, d))),
            Ok(_) => match seal(&workspace) {
                Err(faults) => {
                    validation.extend(faults.into_iter().map(|d| in_child(&child.name, d)))
                }
                Ok(artifact) => children.push(SealedChild {
                    name: child.name.clone(),
                    workspace,
                    artifact,
                }),
            },
        }
    }
    if !filling.is_empty() {
        return Err((Stage::Filling, filling));
    }
    if !validation.is_empty() {
        return Err((Stage::Validation, validation));
    }
    let offered: BTreeMap<String, CallableDependency> = children
        .iter()
        .map(|c| (c.name.clone(), callable(&c.artifact)))
        .collect();
    let faults = interface_faults(&parent.draft, &offered);
    if !faults.is_empty() {
        return Err((Stage::Filling, faults));
    }
    let mut workspace = parent.clone();
    workspace.record.callables.extend(offered);
    Ok((workspace, children))
}

/// Every diagnostic for a parent and its children: each child's first, then
/// how the parent calls them, then the parent's own, as [`check`] gives them.
/// With no children this is exactly [`check`], at the stage it reached.
pub fn check_family(parent: &Workspace, children: &[ChildDraft]) -> (Stage, Vec<Diagnostic>) {
    let (workspace, sealed) = match seal_children(parent, children) {
        Ok(done) => done,
        Err(faults) => return faults,
    };
    let offered = offered(&sealed);
    match fill(&workspace) {
        Err(faults) => (
            Stage::Filling,
            name_children(&workspace.draft, &offered, faults),
        ),
        Ok(_) => (
            Stage::Validation,
            name_children(&workspace.draft, &offered, check(&workspace)),
        ),
    }
}

/// Seals every child, then the parent with the just-sealed children as its
/// callables. With no children the parent seals exactly as [`seal`] does.
pub fn seal_family(
    parent: &Workspace,
    children: &[ChildDraft],
) -> Result<SealedFamily, (Stage, Vec<Diagnostic>)> {
    let (workspace, children) = seal_children(parent, children)?;
    let offered = offered(&children);
    if let Err(faults) = fill(&workspace) {
        return Err((
            Stage::Filling,
            name_children(&workspace.draft, &offered, faults),
        ));
    }
    match seal(&workspace) {
        Ok(artifact) => Ok(SealedFamily {
            workspace,
            artifact,
            children,
        }),
        Err(faults) => Err((
            Stage::Validation,
            name_children(&workspace.draft, &offered, faults),
        )),
    }
}

fn offered(children: &[SealedChild]) -> BTreeMap<String, CallableDependency> {
    children
        .iter()
        .map(|c| (c.name.clone(), callable(&c.artifact)))
        .collect()
}
