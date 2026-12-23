//! Real subprocess tests keep environment overrides local to the child.
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Command, Output},
};
use tempfile::TempDir;

struct Host {
    dir: TempDir,
}
impl Host {
    fn new(dev: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let docker = dir.path().join("docker");
        fs::write(&docker, r#"#!/usr/bin/env python3
import json, os, sys
from pathlib import Path
root = Path(os.environ['HOST_FIXTURE'])
a = sys.argv[1:]
with (root / 'calls').open('a') as f: f.write(json.dumps(a) + '\n')
if a[0] == 'ps':
    print('fixture')
elif a[0] == 'inspect':
    print((root / 'labels').read_text(), json.dumps(json.loads((root / 'mounts').read_text())))
elif 'healthcheck' in a:
    if (root / 'fail_first_probe').exists():
        (root / 'fail_first_probe').unlink()
        sys.exit(1)
    if (root / 'unhealthy').exists():
        print('private value', file=sys.stderr)
        sys.exit(1)
    sys.exit(0)
elif 'ps' in a:
    print(json.dumps({'Service':'server','State':'running','Health':'healthy','ExitCode':0,'Command':'private value'}))
elif (root / 'fail').exists():
    print('private value', file=sys.stderr)
    sys.exit(1)
"#).unwrap();
        fs::set_permissions(docker, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(dir.path().join("mounts"), "[]").unwrap();
        let mut files = vec![dir.path().join("compose.yaml")];
        if dev {
            files.push(dir.path().join("compose.dev.yaml"));
        }
        files.push(dir.path().join("compose.workers.yaml"));
        files.push(dir.path().join("compose.dashboard.yaml"));
        let labels = json!({
            "com.docker.compose.project":"fixture",
            "com.docker.compose.project.working_dir":dir.path(),
            "com.docker.compose.project.config_files":files.iter().map(|p| p.to_str().unwrap()).collect::<Vec<_>>().join(","),
            "com.docker.compose.project.environment_file":dir.path().join("stack.env"),
        });
        fs::write(dir.path().join("labels"), labels.to_string()).unwrap();
        Self { dir }
    }
    fn path(&self) -> &Path {
        self.dir.path()
    }
    fn command(&self) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_aqv2"));
        c.env_remove("AQ_CHANNEL")
            .env_remove("AQ_COMPOSE_PROJECT_DIR")
            .env_remove("AQ_COMPOSE_PROJECT_NAME")
            .env_remove("AQ_COMPOSE_FILES")
            .env_remove("AQ_COMPOSE_ENV_FILES")
            .env("AQ_CLI_CONFIG", self.path().join("cli.toml"))
            .env("HOST_FIXTURE", self.path())
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    self.path().display(),
                    std::env::var("PATH").unwrap()
                ),
            );
        c
    }
    fn run(&self, args: &[&str]) -> Output {
        self.command().args(args).output().unwrap()
    }
    fn calls(&self) -> Vec<Vec<String>> {
        fs::read_to_string(self.path().join("calls"))
            .unwrap()
            .lines()
            .map(|s| serde_json::from_str(s).unwrap())
            .collect()
    }
    fn prefix(&self, dev: bool) -> Vec<String> {
        let mut args = vec![
            "compose".into(),
            "--project-directory".into(),
            self.path().display().to_string(),
            "--project-name".into(),
            "fixture".into(),
        ];
        for f in [
            "compose.yaml",
            "compose.dev.yaml",
            "compose.workers.yaml",
            "compose.dashboard.yaml",
        ] {
            if f == "compose.dev.yaml" && !dev {
                continue;
            }
            args.extend(["-f".into(), self.path().join(f).display().to_string()]);
        }
        args.extend([
            "--env-file".into(),
            self.path().join("stack.env").display().to_string(),
        ]);
        args
    }
    fn expected(&self, dev: bool, tail: &[&str]) -> Vec<String> {
        let mut p = self.prefix(dev);
        p.extend(tail.iter().map(|s| s.to_string()));
        p
    }
}
#[test]
fn host_help() {
    let h = Host::new(false);
    for verb in ["start", "stop", "restart", "status"] {
        let out = h.run(&[verb, "--help"]);
        assert!(out.status.success(), "{out:?}");
        assert!(
            String::from_utf8(out.stdout)
                .unwrap()
                .contains("--compose-file")
        );
    }
    assert!(!h.path().join("calls").exists());
}
#[test]
fn host_layouts_exact_commands_and_persistence() {
    for dev in [false, true] {
        let h = Host::new(dev);
        for args in [
            vec!["start"],
            vec!["stop"],
            vec!["restart"],
            vec!["stop", "--service", "server"],
            vec!["start", "--service", "postgres"],
        ] {
            let out = h.run(&args);
            assert!(out.status.success(), "{out:?}");
        }
        let calls = h.calls();
        let compose: Vec<_> = calls.into_iter().filter(|a| a[0] == "compose").collect();
        assert_eq!(
            compose,
            vec![
                h.expected(dev, &["up", "-d"]),
                h.expected(dev, &["exec", "-T", "server", "aq-server", "healthcheck"]),
                h.expected(dev, &["stop"]),
                h.expected(dev, &["stop", "server"]),
                h.expected(
                    dev,
                    &["up", "-d", "--no-deps", "--force-recreate", "server"]
                ),
                h.expected(dev, &["exec", "-T", "server", "aq-server", "healthcheck"]),
                h.expected(dev, &["stop", "server"]),
                h.expected(dev, &["up", "-d", "postgres"]),
                h.expected(dev, &["exec", "-T", "server", "aq-server", "healthcheck"]),
            ]
        );
        let saved = fs::read_to_string(h.path().join("cli.toml")).unwrap();
        assert!(saved.contains("compose.workers.yaml") && saved.contains("stack.env"));
        // Saved deployment still works after all labelled containers disappear.
        let docker = h.path().join("docker");
        let source = fs::read_to_string(&docker)
            .unwrap()
            .replace("print('fixture')", "pass");
        fs::write(docker, source).unwrap();
        assert!(h.run(&["stop"]).status.success());
    }
}
// A slow subprocess may consume the whole timeout in a single probe.
// Prove retry behavior by making success depend on the second probe.
#[test]
fn host_restart_retries_health_until_ready() {
    let h = Host::new(false);
    fs::write(h.path().join("fail_first_probe"), "").unwrap();
    let out = h.run(&["restart"]);
    assert!(out.status.success(), "{out:?}");
    let probes = h
        .calls()
        .into_iter()
        .filter(|a| a.iter().any(|s| s == "healthcheck"))
        .count();
    assert_eq!(probes, 2);
}

#[test]
fn host_restart_timeout_and_compose_error_are_nonzero_and_private() {
    let h = Host::new(false);
    fs::write(h.path().join("unhealthy"), "").unwrap();
    let out = h.run(&["restart", "--timeout", "1"]);
    assert_eq!(out.status.code(), Some(16));
    assert!(String::from_utf8_lossy(&out.stderr).contains("Timed out waiting"));
    assert!(!String::from_utf8_lossy(&out.stderr).contains("private value"));
    assert!(!String::from_utf8_lossy(&out.stdout).contains("private value"));
    let compose: Vec<_> = h
        .calls()
        .into_iter()
        .filter(|a| a[0] == "compose")
        .collect();
    assert_eq!(compose[0], h.expected(false, &["stop", "server"]));
    assert_eq!(
        compose[1],
        h.expected(
            false,
            &["up", "-d", "--no-deps", "--force-recreate", "server"]
        )
    );
    // Startup can consume the timeout before any probe runs. Every probe
    // that does run must use the selected deployment; its count is irrelevant.
    for probe in &compose[2..] {
        assert_eq!(
            *probe,
            h.expected(false, &["exec", "-T", "server", "aq-server", "healthcheck"])
        );
    }
    fs::write(h.path().join("fail"), "").unwrap();
    let out = h.run(&["stop"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(!String::from_utf8_lossy(&out.stderr).contains("private value"));
    assert!(!String::from_utf8_lossy(&out.stdout).contains("private value"));
}
#[test]
fn host_overrides_and_management_refusal() {
    let h = Host::new(true);
    let out = h.run(&[
        "stop",
        "--project-dir",
        h.path().to_str().unwrap(),
        "--project-name",
        "custom",
        "--compose-file",
        "compose.yaml",
        "--env-file",
        "custom.env",
    ]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        h.calls().last().unwrap(),
        &vec![
            "compose",
            "--project-directory",
            h.path().to_str().unwrap(),
            "--project-name",
            "custom",
            "-f",
            "compose.yaml",
            "--env-file",
            "custom.env",
            "stop"
        ]
    );
    for marker in ["mount", "label", "config", "env"] {
        let h = Host::new(false);
        if marker == "mount" {
            fs::write(h.path().join("status.json"), "{}").unwrap();
            fs::write(
                h.path().join("mounts"),
                json!([{"Destination":"/updater/status", "Source":h.path()}]).to_string(),
            )
            .unwrap();
        }
        if marker == "label" {
            let mut labels: Value =
                serde_json::from_str(&fs::read_to_string(h.path().join("labels")).unwrap())
                    .unwrap();
            labels["com.docker.compose.systemd.unit"] = json!("custom.service");
            fs::write(h.path().join("labels"), labels.to_string()).unwrap();
        }
        if marker == "config" {
            fs::write(h.path().join("updater.toml"), "").unwrap();
        }
        let args = if marker == "env" {
            vec!["restart", "--env-file", "release.env"]
        } else {
            vec!["restart"]
        };
        let out = h.run(&args);
        assert_eq!(out.status.code(), Some(1), "{marker}: {out:?}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("systemctl"));
        assert!(!h.calls().iter().any(|a| a[0] == "compose"));
    }
    let out = Host::new(false)
        .command()
        .env("AQ_CHANNEL", "unix:/not-used")
        .args(["start"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(14));
}
#[tokio::test]
async fn host_status_includes_compose_and_server_status() {
    let mut server = super::server(vec![(
        axum::http::StatusCode::OK,
        json!({"version":{"source_revision":"revision","server_version":"0.1.0"},"health":"healthy"}),
    )])
    .await;
    let h = Host::new(true);
    let mut command = tokio::process::Command::from(h.command());
    let out = command
        .args(["--json", "--local", "--origin", &server.origin, "status"])
        .output()
        .await
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let value: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        value["data"]["server.status"]["source_revision"],
        "revision"
    );
    assert_eq!(value["data"]["server.status"]["version"], "0.1.0");
    assert_eq!(value["data"]["services"][0]["service"], "server");
    assert!(!String::from_utf8_lossy(&out.stdout).contains("private value"));
    assert_eq!(server.next().await.path, "/api/v1/commands/server.status");
    assert!(
        h.calls()
            .contains(&h.expected(true, &["ps", "--all", "--format", "json"]))
    );
}

#[test]
fn host_env_overrides_and_explicit_config() {
    let h = Host::new(false);
    let config = h.path().join("selected.toml");
    fs::write(&config, format!(
        "project_dir = {:?}\nproject_name = 'saved'\nfiles = ['compose.yaml']\nenv_files = ['saved.env']\n",
        h.path().to_str().unwrap()
    )).unwrap();
    let out = h
        .command()
        .env("AQ_COMPOSE_PROJECT_NAME", "override")
        .env("AQ_COMPOSE_FILES", "compose.yaml,compose.dev.yaml")
        .env("AQ_COMPOSE_ENV_FILES", "first.env,second.env")
        .args(["stop", "--config", config.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        h.calls().last().unwrap(),
        &vec![
            "compose",
            "--project-directory",
            h.path().to_str().unwrap(),
            "--project-name",
            "override",
            "-f",
            "compose.yaml",
            "-f",
            "compose.dev.yaml",
            "--env-file",
            "first.env",
            "--env-file",
            "second.env",
            "stop"
        ]
    );
    assert!(!h.path().join("cli.toml").exists());
    assert!(fs::read_to_string(config).unwrap().contains("override"));
}

#[test]
fn host_ambiguous_discovery_requires_selection_and_manual_spool_is_allowed() {
    let h = Host::new(false);
    let path = h.path().join("labels");
    let first = fs::read_to_string(&path).unwrap();
    let mut second: Value = serde_json::from_str(&first).unwrap();
    second["com.docker.compose.project"] = json!("second");
    fs::write(&path, format!("{first} []\n{second}")).unwrap();
    let out = h.run(&["start"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("Multiple Compose deployments"));
    fs::write(
        h.path().join("mounts"),
        json!([{"Destination":"/updater/status", "Source":h.path()}]).to_string(),
    )
    .unwrap();
    let out = h.run(&["stop", "--project-name", "fixture"]);
    assert!(out.status.success(), "{out:?}");
}
