//! S7: the published deprecation metadata is generated from the registry.
#[test]
fn published_legacy_metadata_matches_the_registry() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../protocol/commands/v1/commands.json");
    let mut published: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let generated = aq_server::commands::document();
    let regenerate = std::env::var_os("AQ_REGENERATE_COMMANDS").is_some();
    let mut checked = 0;
    for spec in aq_server::commands::registry()
        .commands()
        .iter()
        .filter(|c| c.replaced_by.is_some())
    {
        let source = generated["commands"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == spec.name)
            .unwrap();
        let entry = published["commands"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|c| c["name"] == spec.name)
            .unwrap();
        for field in ["summary", "replaced_by"] {
            if regenerate {
                entry[field] = source[field].clone();
            }
            assert_eq!(entry[field], source[field], "{}: {field}", spec.name);
        }
        checked += 1;
    }
    assert_eq!(checked, 36);
    if regenerate {
        // Refresh only this increment's metadata; unrelated catalog drift is
        // outside S7's scope.
        std::fs::write(
            &path,
            format!("{}\n", serde_json::to_string_pretty(&published).unwrap()),
        )
        .unwrap();
    }
}

#[test]
fn operations_docs_use_current_commands() {
    fn markdown(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
        let mut files = Vec::new();
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                files.extend(markdown(&path));
            } else if path.extension().is_some_and(|ext| ext == "md") {
                files.push(path);
            }
        }
        files
    }
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/operations");
    for file in markdown(&root) {
        let text = std::fs::read_to_string(&file).unwrap();
        for command in aq_server::commands::registry()
            .commands()
            .iter()
            .filter(|c| c.replaced_by.is_some())
        {
            assert!(
                !text.contains(command.name),
                "{} names {}",
                file.display(),
                command.name
            );
            let cli = format!("aq {}", command.cli().join(" "));
            assert!(!text.contains(&cli), "{} names {cli}", file.display());
        }
    }
}
