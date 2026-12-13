//! The worked authoring examples (`crates/aq-playbooks-compiler/
//! authoring-examples`), which an authoring agent reads and imitates. Each one is written out by
//! `aq-playbooks examples` and run with the real tools from its root, as an
//! agent runs them: `check` is clean, every case passes under `try`, `seal`
//! writes an artifact that verifies, `compare` reports the kind of change the
//! example shows, and `save` writes the outcome. Each document variant under
//! `stuck/` writes exactly the outcome it shows. So the examples cannot rot.
use aq_playbooks_cli::catalog::{catalog_v2_2, catalog_v2_5};
use aq_playbooks_compiler::docs::example_files;
use aq_playbooks_compiler::draft::{SourceRecord, retain_registry};
use aq_playbooks_model::{Artifact, Registry};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
    time::{SystemTime, UNIX_EPOCH},
};

/// Each example, the catalog it pins, the change `compare` reports against its
/// `previous.artifact.json` (`None`: it has none, and `compare` says so), and
/// the most steps its draft has.
const EXAMPLES: [(&str, Catalog, Option<&str>, usize); 6] = [
    (
        "escalate-on-judgment",
        Catalog::V2_2,
        Some("presentation"),
        13,
    ),
    ("notify-when-ready", Catalog::V2_2, Some("executable"), 10),
    ("route-to-environment", Catalog::V2_5, None, 17),
    ("land-pull-request", Catalog::V2_5, None, 11),
    ("deliver-with-callee", Catalog::V2_5, None, 36),
    ("deliver-with-children", Catalog::V2_5, None, 29),
];
/// The host catalog an example's `catalog.json` is kept from.
#[derive(Clone, Copy)]
enum Catalog {
    V2_2,
    V2_5,
}
const ON_DISK: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../aq-playbooks-compiler/authoring-examples"
);

struct Dir(PathBuf);
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn temp(name: &str) -> Dir {
    let dir = std::env::temp_dir().join(format!(
        "aq-playbooks-examples-{name}-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();
    Dir(dir)
}
fn run(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_aq-playbooks"))
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap()
}
/// Runs the command in `dir`, asserts that it succeeded and returns what it
/// printed.
fn ok(dir: &Path, args: &[&str]) -> Value {
    let out = run(dir, args);
    let printed = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{} {args:?} failed:\n{printed}\n{}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("{args:?} printed no JSON ({e}): {printed}"))
}
/// Writes every example with `aq-playbooks examples` and returns the directory.
fn written(name: &str) -> Dir {
    let dir = temp(name);
    let printed = ok(&dir.0, &["examples", "--output", "."]);
    let mut names: Vec<&str> = EXAMPLES.iter().map(|(name, _, _, _)| *name).collect();
    names.sort();
    assert_eq!(printed["examples"], serde_json::json!(names));
    dir
}
fn json_file(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap())
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

#[test]
fn every_worked_example_checks_saves_and_its_cases_pass() {
    for (name, _, _, _) in EXAMPLES {
        assert!(
            Path::new(ON_DISK).join(name).is_dir(),
            "missing example workspace: {name}"
        );
    }
    let dir = written("tools");
    for (name, catalog_pin, change, max_steps) in EXAMPLES {
        let root = dir.0.join(name);
        let checked = ok(&root, &["check"]);
        assert_eq!(checked["ok"], true, "{name}: {checked:#}");
        assert_eq!(checked["diagnostics"], serde_json::json!([]), "{name}");
        let steps = json_file(&root.join("draft.json"))["steps"]
            .as_object()
            .unwrap()
            .len();
        assert!(steps <= max_steps, "{name} has {steps} steps");

        // The catalog is the one the host places: the pinned catalog (2.2.0,
        // or 2.5.0 for an environment example) kept to what the record allows.
        let record: SourceRecord =
            serde_json::from_value(json_file(&root.join("record.json"))).unwrap();
        let catalog: Registry =
            serde_json::from_value(json_file(&root.join("catalog.json"))).unwrap();
        let pinned = match catalog_pin {
            Catalog::V2_2 => catalog_v2_2(),
            Catalog::V2_5 => catalog_v2_5(),
        };
        let (kept, _) = retain_registry(&pinned, &record.commands, &record.events).unwrap();
        assert_eq!(
            catalog, kept,
            "{name}: catalog.json is not the pinned catalog as the record keeps it"
        );

        let case_count = verify_cases(&root, "cases");
        // A child's cases pass against that child, as `try` runs them.
        let children = child_names(&root);
        for child in &children {
            verify_cases(&root, &format!("children/{child}/cases"));
        }
        // The sealed artifact verifies, and is the one save records.
        let sealed = ok(&root, &["seal", "--output", "sealed.artifact.json"]);
        let bytes = fs::read(root.join("sealed.artifact.json")).unwrap();
        let artifact = Artifact::from_canonical_bytes(&bytes).unwrap();
        artifact.verify().unwrap();
        assert_eq!(sealed["artifact"], artifact.digest.as_str(), "{name}");

        let compared = ok(&root, &["compare"]);
        match change {
            Some(change) => {
                assert_eq!(compared["change"], change, "{name}: {compared:#}");
                assert_eq!(compared["abilities_changed"], false, "{name}");
                assert_eq!(compared["diff"]["source_changed"], true, "{name}");
            }
            // No playbook is active yet: there is nothing to compare with.
            None => assert_eq!(compared, serde_json::json!({"previous": null}), "{name}"),
        }

        let saved = ok(&root, &["save"]);
        assert_eq!(saved["saved"], true, "{name}: {saved:#}");
        assert_eq!(saved["artifact"], artifact.digest.as_str(), "{name}");
        let outcome = json_file(&root.join("out/outcome.json"));
        assert_eq!(outcome["kind"], "saved", "{name}");
        assert_eq!(outcome["artifact"], artifact.digest.as_str(), "{name}");
        assert_eq!(outcome["cases"].as_array().unwrap().len(), case_count);
        let saved: Vec<&str> = outcome["children"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            saved,
            children.iter().map(String::as_str).collect::<Vec<_>>(),
            "{name}"
        );
    }
}

/// The child playbooks of a workspace, by name: `children/<name>/`.
fn child_names(root: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(root.join("children")) else {
        return vec![];
    };
    let mut names: Vec<String> = entries
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// One workspace, one document: `deliver-with-children` rebuilds the
/// `deliver-with-callee` and `land-pull-request` pair, and moves the
/// rebuild phase into a child of its own. `save` holds the parent and both
/// children, each with its own cases and sealed artifact, and the parent
/// calls the children it just sealed.
#[test]
fn one_workspace_saves_a_parent_and_its_two_children() {
    use aq_playbooks_compiler::draft::{Workspace, read_children, seal_family};

    let dir = written("children");
    let root = dir.0.join("deliver-with-children");
    let parent = Workspace::read(&root).unwrap();
    let drafts = read_children(&root).unwrap();
    let family = seal_family(&parent, &drafts).unwrap();
    assert_eq!(
        family
            .children
            .iter()
            .map(|c| c.name.as_str())
            .collect::<Vec<_>>(),
        ["land", "rebuild"]
    );
    let saved = ok(&root, &["save"]);
    assert_eq!(saved["artifact"], family.artifact.digest.as_str());
    let outcome = json_file(&root.join("out/outcome.json"));
    assert_eq!(outcome["artifact"], family.artifact.digest.as_str());
    assert_eq!(outcome["draft"], json_file(&root.join("draft.json")));
    assert_eq!(outcome["children"].as_array().unwrap().len(), 2);
    for (saved, sealed) in outcome["children"]
        .as_array()
        .unwrap()
        .iter()
        .zip(&family.children)
    {
        let name = &sealed.name;
        let child = sealed.artifact.content.playbook.clone();
        assert_eq!(saved["name"], name.as_str());
        assert_eq!(saved["artifact"], sealed.artifact.digest.as_str());
        let draft = json_file(&root.join(format!("children/{name}/draft.json")));
        assert_eq!(saved["draft"], draft);
        let cases = fs::read_dir(root.join(format!("children/{name}/cases"))).unwrap();
        assert_eq!(saved["cases"].as_array().unwrap().len(), cases.count());
        // The child: bound under the parent, the parent's scope and
        // authority, its own purpose, and no trigger of its own.
        assert_eq!(child.id, format!("aq.deliver_with_children.{name}"));
        assert_eq!(child.scope, parent.record.scope);
        assert_eq!(child.purpose, draft["purpose"].as_str().unwrap());
        assert!(child.triggers.is_empty());
        assert!(
            child
                .required_capabilities
                .is_subset(&parent.record.capabilities)
        );
        // The parent calls the artifact just sealed, with its interface.
        let called = &family.artifact.content.dependencies[name];
        assert_eq!(called.artifact, sealed.artifact.digest);
        assert_eq!(called.binding, child.id);
        assert_eq!(called.interfaces, child.entries);
    }
    // The landing child is the landing example's draft, unchanged.
    let landing: Value = serde_json::from_str(
        &fs::read_to_string(Path::new(ON_DISK).join("land-pull-request/draft.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(outcome["children"][0]["draft"], landing);
    // The record lists no child: the workspace's children/ gives them.
    assert!(parent.record.callables.is_empty());
}

/// A workspace without `children/` saves the outcome a single draft
/// always has, with an empty `children` list.
#[test]
fn a_workspace_without_children_saves_an_empty_children_list() {
    use aq_playbooks_compiler::draft::{Workspace, seal};

    let dir = written("no-children");
    let root = dir.0.join("land-pull-request");
    let artifact = seal(&Workspace::read(&root).unwrap()).unwrap();
    ok(&root, &["save"]);
    let outcome = json_file(&root.join("out/outcome.json"));
    let keys: BTreeSet<&str> = outcome
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        keys,
        BTreeSet::from([
            "kind",
            "draft",
            "cases",
            "artifact",
            "facts_digest",
            "children"
        ])
    );
    assert_eq!(outcome["children"], serde_json::json!([]));
    assert_eq!(outcome["artifact"], artifact.digest.as_str());
    assert_eq!(outcome["draft"], json_file(&root.join("draft.json")));
}

/// The diagnostics of a parent's call to a child (`steps.<step>`), with
/// what `check` printed.
fn call_faults(root: &Path, step: &str) -> (Value, Vec<Value>) {
    let out = run(root, &["check"]);
    assert!(!out.status.success());
    let printed: Value = serde_json::from_slice(&out.stdout).unwrap();
    let at = format!("draft.json:steps.{step}");
    let found = printed["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|d| d["path"].as_str().unwrap().starts_with(&at))
        .cloned()
        .collect();
    (printed, found)
}

/// A parent that calls a child with an input the child does not accept, an
/// outcome the child cannot return, or an entry it does not have is
/// refused, and the diagnostic names the child and the call step.
#[test]
fn a_call_that_does_not_fit_its_child_names_the_child_and_the_step() {
    let dir = written("child-mismatch");
    let root = dir.0.join("deliver-with-children");
    let original = json_file(&root.join("draft.json"));
    let write = |draft: &Value| {
        fs::write(
            root.join("draft.json"),
            serde_json::to_vec_pretty(draft).unwrap(),
        )
        .unwrap()
    };

    // An outcome the child cannot return.
    let mut draft = original.clone();
    draft["steps"]["land"]["edges"]["merged_twice"] = "admit".into();
    write(&draft);
    let (printed, found) = call_faults(&root, "land");
    assert_eq!(printed["stage"], "filling", "{printed:#}");
    assert_eq!(found.len(), 1, "{printed:#}");
    assert_eq!(found[0]["code"], "call_interface");
    assert_eq!(found[0]["path"], "draft.json:steps.land.edges.merged_twice");
    let message = found[0]["message"].as_str().unwrap();
    assert!(
        message.contains("step land calls the child playbook \"land\""),
        "{message}"
    );
    assert!(
        message.contains("never ends with outcome \"merged_twice\""),
        "{message}"
    );

    // An entry the child does not have.
    let mut draft = original.clone();
    draft["steps"]["rebuild"]["op"]["entry"] = "again".into();
    write(&draft);
    let (printed, found) = call_faults(&root, "rebuild");
    assert_eq!(found.len(), 1, "{printed:#}");
    assert_eq!(found[0]["code"], "call_interface");
    let message = found[0]["message"].as_str().unwrap();
    assert!(
        message.contains("step rebuild calls the child playbook \"rebuild\""),
        "{message}"
    );
    assert!(message.contains("entry \"again\""), "{message}");

    // A wrong input: the step is mapped to the child it calls.
    let mut draft = original.clone();
    draft["steps"]["u_land"]["op"]["input"]["fields"]["expected_head_sha"] =
        serde_json::json!({"op": "literal", "value": 5});
    write(&draft);
    let (printed, found) = call_faults(&root, "u_land");
    assert_eq!(printed["stage"], "validation", "{printed:#}");
    assert!(!found.is_empty(), "{printed:#}");
    for fault in &found {
        let message = fault["message"].as_str().unwrap();
        assert!(message.contains("expected_head_sha"), "{message}");
        assert!(
            message.contains("step u_land calls the child playbook \"land\""),
            "{message}"
        );
    }

    // A missing input field, and a save that is refused for it.
    let mut draft = original.clone();
    draft["steps"]["rebuild"]["op"]["input"] = serde_json::json!({"op": "object", "fields": {}});
    write(&draft);
    let (printed, found) = call_faults(&root, "rebuild");
    assert!(!found.is_empty(), "{printed:#}");
    assert!(
        found.iter().all(|f| f["message"]
            .as_str()
            .unwrap()
            .contains("step rebuild calls the child playbook \"rebuild\"")),
        "{printed:#}"
    );
    let out = run(&root, &["save"]);
    assert!(!out.status.success());
    assert!(!root.join("out/outcome.json").exists());

    // A child's own faults are placed in its directory: it carries its own
    // purpose and has no trigger.
    write(&original);
    let child = root.join("children/rebuild/draft.json");
    let mut draft = json_file(&child);
    draft.as_object_mut().unwrap().remove("purpose");
    draft["triggers"] = json_file(&root.join("draft.json"))["triggers"].clone();
    fs::write(&child, serde_json::to_vec_pretty(&draft).unwrap()).unwrap();
    let out = run(&root, &["check"]);
    let printed: Value = serde_json::from_slice(&out.stdout).unwrap();
    let paths: BTreeSet<&str> = printed["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["path"].as_str().unwrap())
        .collect();
    assert_eq!(
        paths,
        BTreeSet::from([
            "children/rebuild/draft.json:purpose",
            "children/rebuild/draft.json:triggers"
        ]),
        "{printed:#}"
    );
}

/// Extracting the two landing sequences preserves their boundary: the caller
/// keeps admission and policy, and offers the callee's actual interface and
/// capabilities under a catalog binding, without pinning its next version.
#[test]
fn delivery_calls_the_landing_example_with_a_smaller_draft() {
    use aq_playbooks_compiler::draft::{Workspace, seal};
    use aq_playbooks_model::DependencySelection;

    let root = Path::new(ON_DISK);
    let callee = Workspace::read(&root.join("land-pull-request")).unwrap();
    let caller = Workspace::read(&root.join("deliver-with-callee")).unwrap();
    let landed = seal(&callee).unwrap();
    let delivery = seal(&caller).unwrap();
    let original: Value = serde_json::from_str(include_str!(
        "../../../contracts/aq-host-2.5.0/examples/deliver-with-environments/draft.json"
    ))
    .unwrap();
    let original_steps = original["steps"].as_object().unwrap().len();
    let caller_steps = caller.draft["steps"].as_object().unwrap().len();
    assert_eq!(original_steps, 46);
    assert!(caller_steps + 10 <= original_steps);

    assert_eq!(landed.content.playbook.id, "aq.land_pull_request");
    assert!(landed.content.dependencies.is_empty());
    assert_eq!(delivery.content.dependencies.len(), 1);
    let land = &delivery.content.dependencies["land"];
    assert_eq!(land.binding, landed.content.playbook.id);
    assert_eq!(land.artifact, landed.digest);
    assert_eq!(land.interfaces, landed.content.playbook.entries);
    assert_eq!(
        land.capabilities,
        landed.content.playbook.required_capabilities
    );
    assert!(land.capabilities.is_subset(&caller.record.capabilities));
    assert_eq!(
        land.selection,
        DependencySelection::Catalog {
            allowed_artifacts: BTreeSet::new()
        }
    );

    for (step, merged_target) in [("land", "admit"), ("u_land", "complete")] {
        let call = &caller.draft["steps"][step];
        assert_eq!(call["op"]["kind"], "call");
        assert_eq!(call["op"]["dependency"], "land");
        assert_eq!(call["op"]["mode"], "wait");
        assert_eq!(call["edges"]["merged"], merged_target);
        assert_eq!(call["edges"]["failed"], "failed");
        assert_eq!(call["edges"]["cancelled"], "failed");
    }
    // Both call sites are exercised with every declared and abnormal outcome.
    let required: BTreeSet<_> = land.interfaces["main"]
        .outcomes
        .keys()
        .map(String::as_str)
        .chain(["failed", "cancelled"])
        .collect();
    for prefix in ["built-", "unchanged-"] {
        let mut covered = BTreeSet::new();
        for entry in fs::read_dir(root.join("deliver-with-callee/cases")).unwrap() {
            let path = entry.unwrap().path();
            if path
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with(prefix)
            {
                let case = json_file(&path);
                covered.insert(
                    case["calls"]["land"]["outcome"]
                        .as_str()
                        .unwrap()
                        .to_owned(),
                );
            }
        }
        assert_eq!(
            covered.iter().map(String::as_str).collect::<BTreeSet<_>>(),
            required
        );
    }
}

/// The environment a routing run writes: the `environment` of its
/// `work.route` call, or `None` when it leaves the field out (the host keeps
/// the task's environment) or writes no route.
fn routed_environment(report: &Value) -> Option<String> {
    let calls = report["calls"].as_array().unwrap();
    let route = calls.iter().find(|c| c["command"] == "work.route")?;
    route["input"]["environment"].as_str().map(String::from)
}

/// `route-to-environment` applies the rule of spec 0017 §5.4: the default
/// environment when it provides every need, otherwise the allowed one that
/// does with the fewest extra capabilities, otherwise the task is left for
/// the owner. A tried task keeps its environment, and an owner's choice
/// stands.
#[test]
fn the_routing_example_chooses_the_environment_by_the_rule() {
    let dir = written("route-to-environment");
    let root = dir.0.join("route-to-environment");
    let chosen = |case: &str| {
        let report = ok(&root, &["try", &format!("cases/{case}.json")]);
        assert_eq!(report["passed"], true, "{case}: {report:#}");
        report
    };
    let report = chosen("default_fits");
    assert_eq!(routed_environment(&report).as_deref(), Some("rust-base"));
    // The default lacks a need: the fewest extras win, not the first that fits.
    let report = chosen("fewest_extras");
    assert_eq!(routed_environment(&report).as_deref(), Some("rust-node"));
    let report = chosen("no_default");
    assert_eq!(routed_environment(&report).as_deref(), Some("small"));
    // Nothing fits: no route is written, and the task is left for the owner.
    let report = chosen("nothing_fits_holds");
    assert_eq!(report["outcome"], "unroutable");
    assert_eq!(routed_environment(&report), None);
    assert!(
        report["calls"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["command"] != "work.route")
    );
    // The owner's choice stands: nothing is written.
    let report = chosen("pinned_profile_wins");
    assert_eq!(report["outcome"], "skipped");
    assert_eq!(report["calls"].as_array().unwrap().len(), 1);
    // A tried task writes its route without an environment: the host keeps
    // the environment of the attempt it continues.
    let report = chosen("continuation_keeps_environment");
    assert_eq!(report["outcome"], "routed");
    assert_eq!(routed_environment(&report), None);
    assert!(
        report["calls"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["command"] == "work.route")
    );
}

/// `stuck/<name>.json` shows a document the agent cannot turn into steps
/// (`stuck/<name>.md`), the exact command the agent runs, and the outcome it
/// writes. Run on a workspace holding that document, it writes exactly that.
#[test]
fn each_stuck_document_writes_the_outcome_it_shows() {
    let mut shown = BTreeSet::new();
    // The original three examples also illustrate documents needing clarification.
    for (name, _, _, _) in &EXAMPLES[..3] {
        let stuck: Vec<&str> = example_files()
            .into_iter()
            .map(|(path, _)| path)
            .filter(|path| path.starts_with(&format!("{name}/stuck/")) && path.ends_with(".json"))
            .collect();
        assert!(!stuck.is_empty(), "{name} shows no stuck document");
        for path in stuck {
            let dir = written("stuck");
            let root = dir.0.join(name);
            let example = json_file(&dir.0.join(path));
            let document = example["document"].as_str().unwrap();
            fs::copy(root.join(document), root.join("source.md")).unwrap();
            let args: Vec<&str> = example["run"]
                .as_array()
                .unwrap()
                .iter()
                .map(|a| a.as_str().unwrap())
                .collect();
            shown.insert(args[0].to_string());
            let printed = ok(&root, &args);
            assert_eq!(printed["outcome"], example["writes"], "{path}");
            assert_eq!(
                json_file(&root.join("out/outcome.json")),
                example["writes"],
                "{path}"
            );
            assert!(!example["why"].as_str().unwrap().is_empty(), "{path}");
        }
    }
    assert_eq!(shown, BTreeSet::from(["ask".into(), "unable".into()]));
}

/// `example_files()` is every file under `crates/aq-playbooks-compiler/authoring-examples`, byte for
/// byte, and the documents are written as a person writes them: no
/// identifiers, no code.
#[test]
fn example_files_are_the_examples_on_disk() {
    let mut on_disk = BTreeMap::new();
    walk(Path::new(ON_DISK), Path::new(ON_DISK), &mut on_disk);
    let listed: BTreeMap<String, String> = example_files()
        .into_iter()
        .map(|(path, text)| (path.to_string(), text.to_string()))
        .collect();
    assert_eq!(
        listed.keys().collect::<Vec<_>>(),
        on_disk.keys().collect::<Vec<_>>()
    );
    assert_eq!(listed, on_disk);
    for (path, text) in &listed {
        if path.ends_with(".md") && !path.ends_with("/CATALOG.md") {
            verify_owner_document(Path::new(path), text);
        }
    }
}

/// A fenced block of `GUIDE.md` or `LANGUAGE.md`: its info words, its text
/// (fence indentation removed) and the line it starts on.
struct Block {
    info: Vec<String>,
    body: String,
    line: usize,
}
fn blocks(doc: &str) -> Vec<Block> {
    let mut found = vec![];
    let mut open: Option<(usize, Vec<String>, usize, Vec<String>)> = None;
    for (i, line) in doc.lines().enumerate() {
        let trimmed = line.trim_start();
        let indent = line.len() - trimmed.len();
        match (&mut open, trimmed.strip_prefix("```")) {
            (None, Some(info)) => {
                let info = info.split_whitespace().map(String::from).collect();
                open = Some((indent, info, i + 1, vec![]));
            }
            (Some(_), Some("")) => {
                let (_, info, line, body) = open.take().unwrap();
                found.push(Block {
                    info,
                    body: body.join("\n"),
                    line,
                });
            }
            (Some((indent, _, _, body)), _) => {
                let cut = line.len() - line.trim_start().len();
                body.push(line[cut.min(*indent)..].to_string());
            }
            (None, None) => {}
        }
    }
    found
}
fn role(block: &Block) -> (&str, &str) {
    (
        block.info.first().map_or("", String::as_str),
        block.info.get(1).map_or("", String::as_str),
    )
}
fn option<'b>(block: &'b Block, key: &str) -> Option<&'b str> {
    block
        .info
        .iter()
        .find_map(|word| word.strip_prefix(key)?.strip_prefix('='))
}
/// `want` is in `got`: objects by their listed fields, arrays item by item,
/// and a string with `…` as its pieces in order.
fn fits(want: &Value, got: &Value) -> bool {
    match (want, got) {
        (Value::Object(w), Value::Object(g)) => {
            w.iter().all(|(k, v)| g.get(k).is_some_and(|g| fits(v, g)))
        }
        (Value::Array(w), Value::Array(g)) => {
            w.len() == g.len() && w.iter().zip(g).all(|(a, b)| fits(a, b))
        }
        (Value::String(w), Value::String(g)) if w.contains('…') => {
            let mut rest = g.as_str();
            w.split('…').all(|piece| match rest.find(piece) {
                Some(at) => {
                    rest = &rest[at + piece.len()..];
                    true
                }
                None => false,
            })
        }
        _ => want == got,
    }
}
/// The words of a command line; `"…"` quotes one word.
fn words(line: &str) -> Vec<String> {
    let mut words = vec![];
    let mut current = None;
    let mut quoted = false;
    for c in line.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                current.get_or_insert_with(String::new);
            }
            ' ' if !quoted => words.extend(current.take()),
            c => current.get_or_insert_with(String::new).push(c),
        }
    }
    words.extend(current);
    assert!(!quoted, "an unclosed quote in {line:?}");
    words
}
const DOCUMENTS: [(&str, &str); 2] = [
    ("GUIDE.md", aq_playbooks_compiler::docs::GUIDE),
    ("LANGUAGE.md", aq_playbooks_compiler::docs::LANGUAGE),
];

/// Every command the two documents show runs in the worked example it names
/// and prints what the document says it prints; every case they show runs
/// under `try` as the document says; every case fragment parses; and every
/// `aq-playbooks …` the prose names is one of the commands run.
#[test]
fn every_command_and_case_the_documents_show_runs_as_shown() {
    let mut run_lines = vec![];
    let mut shown = 0;
    for (name, doc) in DOCUMENTS {
        let found = blocks(doc);
        for i in 0..found.len() {
            shown += usize::from(verify_document_block(&found, i, name, &mut run_lines));
        }
    }
    assert!(shown >= 12, "only {shown} commands and cases were run");
    // Every `aq-playbooks …` named in the text is a command run above, with
    // `<…>` standing for any one word, or the first words of one.
    verify_prose_commands(&run_lines);
}

/// `commands describe` and `events describe` carry the same notes as the
/// workspace's `CATALOG.md`, and `CATALOG.md` lists exactly the contract's
/// input fields and outcomes that `describe` shows.
#[test]
fn describe_carries_the_notes_catalog_md_renders() {
    let dir = written("describe");
    for (name, _, _, _) in EXAMPLES {
        let root = dir.0.join(name);
        let catalog = fs::read_to_string(root.join("CATALOG.md")).unwrap();
        for (kind, list) in [("commands", "commands"), ("events", "events")] {
            let names = ok(&root, &[list, "list"]);
            for contract in names.as_array().unwrap() {
                let contract = contract.as_str().unwrap();
                let described = ok(&root, &[list, "describe", contract]);
                verify_contract_notes(&catalog, kind, contract, &described);
            }
        }
    }
}

/// A run that stops on the playbook's own duration limit says so under
/// `try` (here a wait inside a loop body, which `check` does not add up).
#[test]
fn a_run_that_stops_on_its_duration_limit_says_so() {
    let dir = written("duration");
    let root = dir.0.join("notify-when-ready");
    let mut draft = json_file(&root.join("draft.json"));
    draft["steps"]["wait"]["op"]["deadline_ms"] = serde_json::json!(86_400_000);
    draft["steps"]["wait"]["edges"]["timeout"] = serde_json::json!("each");
    draft["steps"]["each"] = serde_json::json!({"op": {"kind": "for_each",
        "collection": {"op": "literal", "value": [1]}, "item": "n", "body": "wait",
        "next": "read", "max_items": 1, "concurrency": 1, "on_failure": "stop"},
        "edges": {}, "on_error": "failed"});
    draft["steps"]["ready"]["edges"]["true"] = serde_json::json!("each");
    fs::write(
        root.join("draft.json"),
        serde_json::to_vec_pretty(&draft).unwrap(),
    )
    .unwrap();
    assert_eq!(ok(&root, &["check"])["ok"], true);
    let out = run(&root, &["try", "cases/still-no-description.json"]);
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["passed"], false);
    assert!(
        report["problems"][0]
            .as_str()
            .unwrap()
            .starts_with("the run stopped at step wait on the playbook's own duration limit: it had run 86400000 ms, and `limits.max_duration_ms` is 86400000."),
        "{report:#}"
    );
}

/// An asynchronous command can answer at once with one of its own outcomes,
/// and the invoke's own edge is taken; a synchronous command cannot be
/// given `at_once`.
#[test]
fn an_answer_at_once_takes_the_invokes_own_edge() {
    let dir = written("at-once");
    let root = dir.0.join("escalate-on-judgment");
    let report = ok(&root, &["try", "cases/judgment-refused-at-once.json"]);
    let steps: Vec<(&str, &str)> = report["calls"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| (c["step"].as_str().unwrap(), c["outcome"].as_str().unwrap()))
        .collect();
    assert_eq!(
        steps,
        [
            ("read", "observed"),
            ("ask", "refused"),
            ("assume", "routed")
        ]
    );
    let notify = dir.0.join("notify-when-ready");
    let mut case = json_file(&notify.join("cases/task-gone.json"));
    case["returns"]["work.read"][0]["at_once"] = serde_json::json!(true);
    fs::write(
        notify.join("cases/x.json"),
        serde_json::to_vec(&case).unwrap(),
    )
    .unwrap();
    let out = run(&notify, &["try", "cases/x.json"]);
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        report["problems"][0]
            .as_str()
            .unwrap()
            .contains("work.read always answers at once; leave at_once out."),
        "{report:#}"
    );
}

fn verify_cases(root: &Path, dir: &str) -> usize {
    let name = root.display();
    // Every case passes, and is named after its file.
    let mut cases: Vec<String> = fs::read_dir(root.join(dir))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    cases.sort();
    assert!(cases.len() >= 5, "{name} has {} cases", cases.len());
    for file in &cases {
        verify_case(root, dir, file);
    }
    cases.len()
}

fn verify_case(root: &Path, dir: &str, file: &str) {
    let name = root.display();
    let report = ok(root, &["try", &format!("{dir}/{file}")]);
    assert_eq!(report["passed"], true, "{name} {file}: {report:#}");
    // A case lists every call the run makes, in order, each with
    // its whole input, and gives no return the run does not use.
    let case = json_file(&root.join(dir).join(file));
    let made: Vec<Value> = report["calls"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| serde_json::json!({"command": c["command"], "input": c["input"]}))
        .collect();
    assert_eq!(
        Value::Array(made.clone()),
        case["expect"]["calls"],
        "{name} {file}"
    );
    for (command, returns) in case["returns"].as_object().unwrap() {
        let used = made.iter().filter(|c| c["command"] == *command).count();
        assert_eq!(
            used,
            returns.as_array().unwrap().len(),
            "{name} {file}: {command}"
        );
    }
    assert_eq!(
        format!("{}.json", report["name"].as_str().unwrap()),
        file,
        "{name}: a case is named after its file"
    );
}

fn walk(root: &Path, dir: &Path, found: &mut BTreeMap<String, String>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            walk(root, &path, found);
        } else {
            let relative = path.strip_prefix(root).unwrap().to_str().unwrap();
            found.insert(relative.into(), fs::read_to_string(&path).unwrap());
        }
    }
}

fn verify_owner_document(path: &Path, text: &str) {
    for code in ["`", "work.", "judgment.", "message.", "aq.", "_"] {
        assert!(!text.contains(code), "{} contains {code:?}", path.display());
    }
}

fn verify_document_block(
    found: &[Block],
    i: usize,
    name: &str,
    run_lines: &mut Vec<Vec<String>>,
) -> bool {
    use aq_playbooks_simulation::{CaseReturn, CaseStart};
    let block = &found[i];
    let at = format!("{name} line {}", block.line);
    let next = found.get(i + 1);
    let expected = |r: &str| {
        next.filter(|b| role(b) == ("json", r)).map(|b| -> Value {
            serde_json::from_str(&b.body).unwrap_or_else(|e| panic!("{at}: {e}"))
        })
    };
    match role(block) {
        ("sh", _) => {
            run_document_commands(block, &at, expected("output"), run_lines);
            return true;
        }
        ("json", "case") => {
            verify_document_case(block, &at, expected("report"));
            return true;
        }
        ("json", "start") => {
            serde_json::from_str::<CaseStart>(&block.body).unwrap_or_else(|e| panic!("{at}: {e}"));
        }
        ("json", "returns") => {
            serde_json::from_str::<BTreeMap<String, Vec<CaseReturn>>>(&block.body)
                .unwrap_or_else(|e| panic!("{at}: {e}"));
        }
        // An output or a report shows what the block before it
        // printed, so it must follow its command.
        ("json", "output") => {
            let before = i.checked_sub(1).map(|j| role(&found[j]).0);
            assert_eq!(before, Some("sh"), "{at}: an output follows its command");
        }
        ("json", "report") => {
            let before = i.checked_sub(1).map(|j| role(&found[j]));
            assert_eq!(
                before,
                Some(("json", "case")),
                "{at}: a report follows its case"
            );
        }
        ("json", _) | ("", _) => {}
        (other, _) => panic!("{at}: a {other} block is not run by any test"),
    }
    false
}

fn run_document_commands(
    block: &Block,
    at: &str,
    want: Option<Value>,
    run_lines: &mut Vec<Vec<String>>,
) {
    let (_, example) = role(block);
    let dir = written("docs");
    let root = dir.0.join(example);
    if let Some(document) = option(block, "doc") {
        fs::copy(root.join(document), root.join("source.md")).unwrap();
    }
    let cwd = option(block, "in").map_or(root.clone(), |sub| root.join(sub));
    let lines: Vec<&str> = block
        .body
        .lines()
        .filter(|l| !l.trim().is_empty())
        .collect();

    for (k, line) in lines.iter().enumerate() {
        let args = words(line);
        assert_eq!(args[0], "aq-playbooks", "{at}: {line}");
        let command: Vec<&str> = args[1..].iter().map(String::as_str).collect();
        let out = run(&cwd, &command);
        let printed: Value = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|e| panic!("{at}: {line} printed no JSON ({e})"));
        match (&want, k + 1 == lines.len()) {
            (Some(want), true) => assert!(
                fits(want, &printed),
                "{at}: {line} printed {printed:#}, not {want:#}"
            ),
            _ => assert!(out.status.success(), "{at}: {line} failed: {printed:#}"),
        }
        run_lines.push(args);
    }
}

fn verify_document_case(block: &Block, at: &str, want: Option<Value>) {
    let example = block
        .info
        .get(2)
        .unwrap_or_else(|| panic!("{at}: name the example"));
    let case: Value = serde_json::from_str(&block.body).unwrap_or_else(|e| panic!("{at}: {e}"));
    let dir = written("docs-case");
    let root = dir.0.join(example);
    let file = format!("cases/{}.json", case["name"].as_str().unwrap());
    fs::write(root.join(&file), &block.body).unwrap();
    let out = run(&root, &["try", &file]);
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    match want {
        Some(want) => assert!(fits(&want, &report), "{at}: try reports {report:#}"),
        None => assert_eq!(report["passed"], true, "{at}: {report:#}"),
    }
}

fn verify_prose_commands(run_lines: &[Vec<String>]) {
    for (name, doc) in DOCUMENTS {
        let mut fenced = false;
        for line in doc.lines() {
            if line.trim_start().starts_with("```") {
                fenced = !fenced;
                continue;
            }
            if fenced {
                continue;
            }
            for span in line.split('`').skip(1).step_by(2) {
                let Some(rest) = span.strip_prefix("aq-playbooks ") else {
                    continue;
                };
                let matches = command_was_run(rest, run_lines);
                assert!(
                    matches,
                    "{name}: `{span}` is not a command the documents run"
                );
            }
        }
    }
}

fn command_was_run(rest: &str, run_lines: &[Vec<String>]) -> bool {
    let named = words(rest);
    run_lines.iter().any(|ran| {
        ran.len() > named.len()
            && named
                .iter()
                .zip(&ran[1..])
                .all(|(n, r)| (n.starts_with('<') && n.ends_with('>')) || n == r)
    })
}

fn verify_contract_notes(catalog: &str, kind: &str, contract: &str, described: &Value) {
    // The notes of the catalog the example pins: a contract 2.5.0
    // changed has the 2.5.0 notes.
    let mut bare = described.clone();
    bare.as_object_mut().unwrap().remove("notes");
    let notes = aq_playbooks_compiler::docs::published_notes(kind, contract, &bare)
        .or_else(|| aq_playbooks_compiler::docs::notes(kind, contract))
        .unwrap();
    assert_eq!(described["notes"], notes, "{contract}");
    let section = catalog
        .split(&format!("\n### `{contract}` "))
        .nth(1)
        .unwrap_or_else(|| panic!("CATALOG.md has no {contract}"))
        .split("\n### ")
        .next()
        .unwrap();
    let rows = |schema: &Value| -> Vec<String> {
        schema["properties"]
            .as_object()
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default()
    };
    let fields = if kind == "commands" {
        rows(&described["input"])
    } else {
        rows(&described["payload"])
    };
    for field in fields {
        assert!(
            section.contains(&format!("| `{field}` |")),
            "{contract}.{field}"
        );
    }
    if let Some(outcomes) = described["outcomes"].as_object() {
        for outcome in outcomes.keys() {
            assert!(
                section.contains(&format!("| `{outcome}` |")),
                "{contract} {outcome}"
            );
        }
    }
}
