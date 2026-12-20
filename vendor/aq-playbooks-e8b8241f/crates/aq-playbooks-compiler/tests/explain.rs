#![cfg(feature = "scoped_playbooks")]
use aq_playbooks_compiler::draft::{Workspace, read_children, seal_family};
use aq_playbooks_model::explain::describe;
use std::{collections::BTreeMap, path::Path};

#[test]
fn deliver_with_children_inspector_snapshot() {
    let root =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("authoring-examples/deliver-with-children");
    let workspace = Workspace::read(&root).unwrap();
    let children = read_children(&root).unwrap();
    let family = seal_family(&workspace, &children).unwrap();
    let dependencies: BTreeMap<_, _> = family
        .children
        .iter()
        .map(|c| (c.artifact.digest.clone(), c.artifact.clone()))
        .collect();
    let graph = describe(&family.artifact, &dependencies);
    for child in &family.children {
        let call = graph
            .steps
            .iter()
            .find(|s| s.detail["dependency"] == child.name)
            .unwrap();
        assert_eq!(
            call.detail["playbook_id"],
            child.artifact.content.playbook.id
        );
        assert!(!call.detail["outcomes"].as_array().unwrap().is_empty());
    }
    let actual = format!("{}\n", serde_json::to_string_pretty(&graph).unwrap());
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/snapshots/deliver-with-children.graph.json");
    if std::env::var_os("UPDATE_EXPLAIN_SNAPSHOTS").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &actual).unwrap();
    }
    assert_eq!(actual, std::fs::read_to_string(path).unwrap());
}
