//! Library discovery shared by playbook and future dashboard callers.
use aq_playbook_host::{model::Registry, plugins::Plugins};
use std::{fs, os::unix::fs::PermissionsExt, path::Path};

struct Packages(tempfile::TempDir);
impl Packages {
    fn new() -> Self {
        let files = Self(tempfile::tempdir().unwrap());
        fs::create_dir(files.0.path().join("vault")).unwrap();
        files.server();
        files.dashboard("ui", "dashboard/index.js", 1, "[]");
        files
    }
    fn root(&self) -> &Path {
        self.0.path()
    }
    fn server(&self) {
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/plugins/test");
        let dest = self.root().join("plugins/test");
        fs::create_dir_all(dest.join("bin")).unwrap();
        fs::create_dir_all(dest.join("contracts")).unwrap();
        for path in [
            "bin/test",
            "contracts/registry.json",
            "contracts/notes.json",
            "plugin.toml",
        ] {
            fs::copy(source.join(path), dest.join(path)).unwrap();
        }
        let secret = self.root().join("vault/plugins/test/secret");
        fs::create_dir_all(secret.parent().unwrap()).unwrap();
        fs::write(&secret, "test value").unwrap();
        fs::set_permissions(secret, fs::Permissions::from_mode(0o600)).unwrap();
    }
    fn dashboard(&self, name: &str, entry: &str, api: u64, commands: &str) {
        let dir = self.root().join("plugins").join(name);
        fs::create_dir_all(dir.join("dashboard")).unwrap();
        fs::write(
            dir.join("dashboard/index.js"),
            "export function register() {}\n",
        )
        .unwrap();
        fs::write(dir.join("plugin.toml"), format!(
            "name = {name:?}\nversion = '1.0.0'\nprotocol = 'aq.plugin/1'\n[dashboard]\nentry = {entry:?}\nhost_api = {api}\ncommands = {commands}\n"
        )).unwrap();
    }
    fn neighbor(&self) {
        let src = self.root().join("plugins/test");
        let dest = self.root().join("plugins/peer");
        fs::create_dir_all(dest.join("bin")).unwrap();
        fs::create_dir_all(dest.join("contracts")).unwrap();
        fs::copy(src.join("bin/test"), dest.join("bin/test")).unwrap();
        for path in [
            "plugin.toml",
            "contracts/registry.json",
            "contracts/notes.json",
        ] {
            let text = fs::read_to_string(src.join(path))
                .unwrap()
                .replace("name = \"test\"", "name = \"peer\"")
                .replace("ext.test", "ext.peer");
            let text = if path == "plugin.toml" {
                text.split("[dashboard]").next().unwrap()
            } else {
                &text
            };
            fs::write(dest.join(path), text).unwrap();
        }
    }
    fn combined(&self) {
        let dir = self.root().join("plugins/test");
        let path = dir.join("plugin.toml");
        let mut manifest = fs::read_to_string(&path).unwrap();
        manifest.push_str("\n[dashboard]\nentry = 'dashboard/index.js'\nhost_api = 1\ncommands = ['ext.test.ping']\n");
        fs::write(path, manifest).unwrap();
        fs::create_dir(dir.join("dashboard")).unwrap();
        fs::write(
            dir.join("dashboard/index.js"),
            "export function register() {}\n",
        )
        .unwrap();
    }
    fn discover(&self) -> Plugins {
        Plugins::discover(
            &self.root().join("plugins"),
            &self.root().join("state"),
            &self.root().join("vault"),
        )
    }
}

#[test]
fn independent_parts_and_missing_dashboard_preserve_server() {
    let files = Packages::new();
    let plugins = files.discover();
    assert!(plugins.get("test").is_some());
    assert!(plugins.get("ui").is_none());
    let dashboards: Vec<_> = plugins.dashboards().collect();
    assert_eq!(dashboards.len(), 1);
    assert_eq!(dashboards[0].name, "ui");
    assert_eq!(dashboards[0].version, "1.0.0");
    assert!(dashboards[0].commands.is_empty());
    files.combined();
    let plugins = files.discover();
    assert_eq!(plugins.dashboards().count(), 2);
    assert_eq!(
        plugins
            .dashboards()
            .find(|p| p.name == "test")
            .unwrap()
            .commands,
        ["ext.test.ping"]
    );
    fs::remove_dir_all(files.root().join("plugins/test/dashboard")).unwrap();
    let plugins = files.discover();
    assert!(plugins.get("test").is_some());
    assert_eq!(plugins.dashboards().count(), 1);
}

#[test]
fn invalid_packages_are_isolated_and_future_versions_remain_discoverable() {
    let files = Packages::new();
    for (name, entry, api, commands) in [
        ("outside", "index.js", 1, "[]"),
        ("parent", "dashboard/../index.js", 1, "[]"),
        ("absolute", "/dashboard/index.js", 1, "[]"),
        ("zero", "dashboard/index.js", 0, "[]"),
        ("foreign", "dashboard/index.js", 1, "['ext.test.ping']"),
        ("absent", "dashboard/index.js", 1, "['ext.absent.missing']"),
        ("future", "dashboard/index.js", 999, "[]"),
    ] {
        files.dashboard(name, entry, api, commands);
    }
    for (name, part) in [("empty", ""), ("partial", "exe = 'bin/test'\n")] {
        let dir = files.root().join("plugins").join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("plugin.toml"),
            format!("name = {name:?}\nversion = '1'\nprotocol = 'aq.plugin/1'\n{part}"),
        )
        .unwrap();
    }
    let plugins = files.discover();
    assert!(plugins.get("test").is_some());
    let names: Vec<_> = plugins
        .dashboards()
        .map(|p| (p.name.as_str(), p.host_api))
        .collect();
    assert_eq!(names, [("future", 999), ("ui", 1)]);
    // Even a server package cannot list a neighbor's or nonexistent command.
    files.combined();
    let manifest = files.root().join("plugins/test/plugin.toml");
    let text = fs::read_to_string(&manifest).unwrap();
    for command in ["ext.ui.ping", "ext.test.missing"] {
        fs::write(&manifest, text.replace("ext.test.ping", command)).unwrap();
        assert!(files.discover().get("test").is_none());
    }
}

#[test]
fn refused_overlay_removes_all_callable_commands_and_preserves_ui() {
    let files = Packages::new();
    files.combined();
    files.neighbor();
    let discovered = files.discover();
    let base = discovered.get("test").unwrap().registry().clone();
    let (plugins, composed) = discovered.overlay(base.clone());
    for (name, command) in &base.commands {
        assert_eq!(composed.commands.get(name), Some(command));
    }
    assert!(composed.commands.contains_key("ext.peer.ping"));
    assert!(plugins.get("peer").is_some());
    assert!(plugins.get("test").is_none());
    assert_eq!(plugins.dashboards().count(), 2);
    let dashboard = plugins.dashboards().find(|p| p.name == "test").unwrap();
    assert!(dashboard.commands.is_empty());
    assert!(dashboard.directory.join("index.js").is_file());
    let (plugins, composed) = files.discover().overlay(Registry::default());
    assert!(plugins.get("test").is_some());
    assert!(composed.commands.contains_key("ext.test.ping"));
    assert_eq!(
        plugins
            .dashboards()
            .find(|p| p.name == "test")
            .unwrap()
            .commands,
        ["ext.test.ping"]
    );
}

#[test]
fn every_partial_server_triple_refuses_the_package_even_with_a_dashboard() {
    let files = Packages::new();
    files.combined();
    let path = files.root().join("plugins/test/plugin.toml");
    let original = fs::read_to_string(&path).unwrap();
    for mask in 1..7 {
        let mut manifest: toml::Table = original.parse().unwrap();
        for (index, field) in ["exe", "contracts", "notes"].iter().enumerate() {
            if mask & (1 << index) == 0 {
                manifest.remove(*field);
            }
        }
        fs::write(&path, toml::to_string(&manifest).unwrap()).unwrap();
        let plugins = files.discover();
        assert!(plugins.get("test").is_none(), "partial server mask {mask}");
        assert_eq!(
            plugins
                .dashboards()
                .map(|p| p.name.as_str())
                .collect::<Vec<_>>(),
            ["ui"]
        );
    }
}
