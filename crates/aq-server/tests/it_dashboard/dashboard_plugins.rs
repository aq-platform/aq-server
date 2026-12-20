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

use super::dashboard_assets::{bundle, request, state};
use aq_server::{
    AppState, build_admin_router_with_dashboard, dashboard_assets::DashboardAssets,
    test_support::TestDb,
};
use axum::{
    Router,
    http::{Request, StatusCode},
};
use serde_json::{Value, json};
use std::sync::Arc;

impl Packages {
    async fn app(
        &self,
        base: &str,
        refused: bool,
    ) -> (TestDb, AppState, Router, tempfile::TempDir) {
        let (db, mut state) = state().await;
        let config_text = format!(
            r#"
format_version=1
environment="production"
[server]
admin_bind="127.0.0.1:0"
worker_bind="127.0.0.1:0"
public_origin="https://aq.example.test"
plugins_dir={:?}
state_root={:?}
[auth]
mode="cloudflare_access"
team_domain="https://fixture.cloudflareaccess.com"
audience="fixture"
[bootstrap]
enabled=false
"#,
            self.root().join("plugins"),
            self.root().join("state")
        );
        fs::write(self.root().join("vault/config.toml"), config_text).unwrap();
        let config = aq_server::config::load(&self.root().join("vault")).unwrap();
        if refused {
            let discovered = self.discover();
            let base = discovered.get("test").unwrap().registry().clone();
            aq_server::test_support::install_plugin_discovery(&config, discovered.overlay(base));
        }
        state.config = Arc::new(config);
        let bundle = bundle();
        let app = build_admin_router_with_dashboard(
            state.clone(),
            Arc::new(DashboardAssets::load(bundle.path()).unwrap()),
        );
        let app = if base.is_empty() {
            app
        } else {
            Router::new().nest(base, app)
        };
        (db, state, app, bundle)
    }
}

#[tokio::test]
async fn read_discovery_is_authenticated_base_aware_and_uses_one_overlay() {
    for base in ["", "/aq/team"] {
        for refused in [false, true] {
            let files = Packages::new();
            files.combined();
            files.neighbor(); // server only: never listed
            files.dashboard("future", "dashboard/index.js", 999, "[]");
            let ui = files.root().join("plugins/ui");
            fs::rename(
                ui.join("dashboard/index.js"),
                ui.join("dashboard/entry #%.js"),
            )
            .unwrap();
            let manifest = fs::read_to_string(ui.join("plugin.toml")).unwrap();
            fs::write(
                ui.join("plugin.toml"),
                manifest.replace("dashboard/index.js", "dashboard/entry #%.js"),
            )
            .unwrap();
            let (_db, state, app, dashboard_bundle) = files.app(base, refused).await;
            // No manifest reads or child invocations on requests, even after router rebuild.
            for name in ["test", "ui", "future"] {
                fs::write(
                    files.root().join(format!("plugins/{name}/plugin.toml")),
                    "broken",
                )
                .unwrap();
            }
            let executable = files.root().join("plugins/test/bin/test");
            let marker = files.root().join("invoked");
            fs::write(executable, format!("#!/bin/sh\ntouch {:?}\n", marker)).unwrap();
            let url = format!("{base}/api/plugins");
            assert_eq!(
                request(&app, Request::get(&url), None).await.0,
                StatusCode::UNAUTHORIZED
            );
            for email in ["owner@example.test", "viewer@example.test"] {
                let (status, headers, body) = request(&app, Request::get(&url), Some(email)).await;
                assert_eq!(status, StatusCode::OK);
                assert_eq!(headers["cache-control"], "no-store");
                let body: Value = serde_json::from_slice(&body).unwrap();
                let commands = if refused {
                    json!([])
                } else {
                    json!(["ext.test.ping"])
                };
                assert_eq!(
                    body,
                    json!({"plugins": [
                        {"name":"future", "version":"1.0.0", "host_api":999,
                         "entry":format!("{base}/plugin-assets/future/index.js"), "commands":[]},
                        {"name":"test", "version":"1.0.0", "host_api":1,
                         "entry":format!("{base}/plugin-assets/test/index.js"), "commands":commands},
                        {"name":"ui", "version":"1.0.0", "host_api":1,
                         "entry":format!("{base}/plugin-assets/ui/entry%20%23%25.js"), "commands":[]}
                    ]})
                );
            }
            let worker = aq_server::build_worker_router(state.clone());
            for path in ["/api/plugins", "/plugin-assets/ui/entry%20%23%25.js"] {
                assert_eq!(
                    request(&worker, Request::get(path), Some("owner@example.test"))
                        .await
                        .0,
                    StatusCode::NOT_FOUND
                );
            }
            let rebuilt = build_admin_router_with_dashboard(
                state,
                Arc::new(DashboardAssets::load(dashboard_bundle.path()).unwrap()),
            );
            let (_, _, body) = request(
                &rebuilt,
                Request::get("/api/plugins"),
                Some("owner@example.test"),
            )
            .await;
            assert_eq!(
                serde_json::from_slice::<Value>(&body).unwrap()["plugins"]
                    .as_array()
                    .unwrap()
                    .len(),
                3
            );
            assert!(!marker.exists());
            assert_eq!(
                request(
                    &app,
                    Request::get(format!("{base}/plugin-assets/ui/entry%20%23%25.js")),
                    Some("viewer@example.test")
                )
                .await
                .0,
                StatusCode::OK
            );
            // A refused overlay still serves its UI.
            assert_eq!(
                request(
                    &app,
                    Request::get(format!("{base}/plugin-assets/test/index.js")),
                    Some("viewer@example.test")
                )
                .await
                .0,
                StatusCode::OK
            );
        }
    }
}

#[tokio::test]
async fn plugin_files_mime_cache_etag_and_confinement() {
    use std::os::unix::{ffi::OsStrExt, fs::symlink};
    for base in ["", "/aq/team"] {
        let files = Packages::new();
        let dir = files.root().join("plugins/ui/dashboard");
        fs::create_dir(dir.join("nested")).unwrap();
        for (extension, _) in MIME_TYPES {
            fs::write(
                dir.join(format!("nested/asset.{extension}")),
                format!("fixture {extension}"),
            )
            .unwrap();
        }
        fs::write(dir.join("secret.txt"), "outside allowlist").unwrap();
        fs::create_dir(dir.join("folder.js")).unwrap();
        let fifo = std::ffi::CString::new(dir.join("pipe.js").as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { nix::libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        symlink("../plugin.toml", dir.join("escape.js")).unwrap();
        symlink("nested", dir.join("link")).unwrap();
        symlink("nested/asset.js", dir.join("internal.js")).unwrap();
        symlink(files.root(), dir.join("outside")).unwrap();
        let (_db, _state, app, _bundle) = files.app(base, false).await;
        for (extension, mime) in MIME_TYPES {
            let url = format!("{base}/plugin-assets/ui/nested/asset.{extension}");
            // Anonymous cannot distinguish existing from missing or unsupported files.
            assert_eq!(
                request(&app, Request::get(&url), None).await.0,
                StatusCode::NOT_FOUND
            );
            for email in ["owner@example.test", "viewer@example.test"] {
                let (status, headers, body) = request(&app, Request::get(&url), Some(email)).await;
                assert_eq!(status, StatusCode::OK, "{url}");
                assert_eq!(headers["content-type"], mime);
                assert_eq!(headers["cache-control"], "no-cache");
                assert_eq!(headers["x-content-type-options"], "nosniff");
                assert_eq!(body, format!("fixture {extension}").as_bytes());
                let etag = headers["etag"].to_str().unwrap();
                for condition in [
                    etag.to_owned(),
                    format!("W/{etag}"),
                    format!("\"other\", {etag}"),
                    "*".to_owned(),
                ] {
                    let (status, cached, body) = request(
                        &app,
                        Request::get(&url).header("if-none-match", condition),
                        Some(email),
                    )
                    .await;
                    assert_eq!(status, StatusCode::NOT_MODIFIED);
                    assert_eq!(cached["cache-control"], "no-cache");
                    assert_eq!(cached["etag"], etag);
                    assert!(body.is_empty());
                }
                assert_eq!(
                    request(
                        &app,
                        Request::get(&url).header("if-none-match", "\"other\""),
                        Some(email)
                    )
                    .await
                    .0,
                    StatusCode::OK
                );
                let (status, _, body) = request(&app, Request::head(&url), Some(email)).await;
                assert_eq!(status, StatusCode::OK);
                assert!(body.is_empty());
            }
        }
        for path in [
            "ui/missing.js",
            "absent/index.js",
            "test/index.js",
            "ui/secret.txt",
            "ui/../plugin.toml",
            "ui/%2e%2e/plugin.toml",
            "ui/%2Fetc/passwd.js",
            "ui//nested/asset.js",
            "ui/folder.js",
            "ui/pipe.js",
            "ui/escape.js",
            "ui/link/asset.js",
            "ui/internal.js",
            "ui/outside/plugins/ui/dashboard/index.js",
            "ui/%00.js",
            "ui/%5Cescape.js",
        ] {
            let url = format!("{base}/plugin-assets/{path}");
            for email in [None, Some("owner@example.test")] {
                let (status, headers, _) = request(
                    &app,
                    Request::get(&url).header("accept", "text/html"),
                    email,
                )
                .await;
                assert_eq!(status, StatusCode::NOT_FOUND, "{url}");
                assert_eq!(headers["cache-control"], "no-store");
                assert_ne!(headers["content-type"], "text/html; charset=utf-8");
            }
        }
        // Replacing a directory with a symlink after startup cannot redirect reads.
        fs::rename(&dir, dir.with_file_name("original")).unwrap();
        symlink(files.root(), &dir).unwrap();
        assert_eq!(
            request(
                &app,
                Request::get(format!("{base}/plugin-assets/ui/nested/asset.js")),
                Some("owner@example.test")
            )
            .await
            .0,
            StatusCode::OK
        );
    }
}
const MIME_TYPES: [(&str, &str); 7] = [
    ("js", "text/javascript"),
    ("mjs", "text/javascript"),
    ("css", "text/css"),
    ("json", "application/json"),
    ("svg", "image/svg+xml"),
    ("png", "image/png"),
    ("woff2", "font/woff2"),
];

#[tokio::test]
async fn plugin_deep_links_serve_spa_and_errors_stay_errors() {
    for base in ["", "/aq/team"] {
        let files = Packages::new();
        let (_db, _state, app, _bundle) = files.app(base, false).await;
        for path in [
            "/plugins/ui",
            "/plugins/ui/",
            "/plugins/ui/page",
            "/plugins/ui/page/",
            "/plugins/ui/page/deep",
            "/plugins/ui/refs/feature%2Fname",
            "/plugins/ui/page%20title",
            "/work/task_1",
            "/settings",
        ] {
            let url = format!("{base}{path}");
            assert_eq!(
                request(&app, Request::get(&url), None).await.0,
                StatusCode::UNAUTHORIZED
            );
            for email in ["owner@example.test", "viewer@example.test"] {
                let (status, headers, body) = request(&app, Request::get(&url), Some(email)).await;
                assert_eq!(status, StatusCode::OK, "{url}");
                assert_eq!(headers["content-type"], "text/html; charset=utf-8");
                assert!(body.starts_with(b"<!doctype html>"));
            }
        }
        for path in [
            "/api/missing",
            "/plugin-assets",
            "/plugin-assets/ui",
            "/plugin-assets/ui/missing.js",
        ] {
            let (status, headers, _) = request(
                &app,
                Request::get(format!("{base}{path}")).header("accept", "text/html"),
                Some("owner@example.test"),
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
            assert_eq!(headers["content-type"], "application/json");
        }
    }
}

mod commands;
