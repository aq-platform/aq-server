//! Legacy settings names retired in S8.
pub(super) const REMOVED: &[&str] = &[
    "intelligence.list",
    "internal.settings.operation.show",
    "internal.settings.set",
    "internal.settings.show",
    "performance.delivery.set",
    "performance.delivery.show",
    "routing.document.show",
    "routing.set",
    "routing.show",
    "session.manual.slots.set",
    "settings.authoring_limits.set",
    "settings.authoring_limits.show",
    "settings.delivery_document.set",
    "settings.delivery_document.show",
    "settings.delivery_limits.set",
    "settings.delivery_limits.show",
    "settings.global_supervisor_document.set",
    "settings.global_supervisor_document.show",
    "settings.node_limits.set",
    "settings.node_limits.show",
    "settings.observation_limits.set",
    "settings.observation_limits.show",
    "settings.profiles.limits.set",
    "settings.profiles.limits.show",
    "settings.routing_document.set",
    "settings.routing_document.show",
    "settings.selection_defaults.set",
    "settings.selection_defaults.show",
    "settings.source_retention_limits.set",
    "settings.source_retention_limits.show",
    "settings.supervisor_document.set",
    "settings.supervisor_document.show",
    "settings.supervisor_limits.set",
    "settings.supervisor_limits.show",
    "supervisor.set",
];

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
        for command in REMOVED {
            assert!(
                !text.contains(command),
                "{} names {}",
                file.display(),
                command
            );
            let cli = format!("aq {}", command.replace('.', " ").replace('_', "-"));
            assert!(!text.contains(&cli), "{} names {cli}", file.display());
        }
    }
}
