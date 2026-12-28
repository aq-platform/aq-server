//! Which release's host scripts and daemon the next operation runs with.
//!
//! `scripts_dir` holds one directory per release copy, named by its commit, and
//! two links. The host file's commands and the service's `ExecStart` go through
//! `current`, and nothing moves a link while an operation is open:
//!
//! - After a deploy that succeeded, the copy that carried it out is known to
//!   work and becomes `fallback`; the new release's own copy becomes `current`.
//! - After a deploy that failed, the two change places. A copy whose scripts
//!   are broken therefore costs one deploy, and the fix ships with the other.
use crate::host::CommandHost;
use crate::protocol::{ErrorCode, Kind, Outcome, Receipt, Request, bounded, valid_commit};
use std::{
    fs, io,
    path::{Path, PathBuf},
};

const CURRENT: &str = "current";
const FALLBACK: &str = "fallback";
/// The daemon in each copy.
const DAEMON: &str = "aq-host-control";

#[derive(Debug, Clone)]
pub struct Scripts {
    dir: PathBuf,
}

impl Scripts {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }
    fn link(&self, name: &str) -> Option<String> {
        let copy = fs::read_link(self.dir.join(name)).ok()?;
        copy.into_os_string().into_string().ok()
    }
    /// Replaces the link as a whole, so a command never finds it missing.
    fn point(&self, name: &str, copy: &str) -> io::Result<()> {
        let staged = self.dir.join(format!(".{name}"));
        let _ = fs::remove_file(&staged);
        std::os::unix::fs::symlink(copy, &staged)?;
        fs::rename(staged, self.dir.join(name))
    }
    /// The copy's daemon runs here and reads this host's file. A copy without
    /// one would leave no host control to repair it with.
    fn usable(&self, copy: &str, config: &Path) -> bool {
        std::process::Command::new(self.dir.join(copy).join(DAEMON))
            .arg("--check")
            .arg("--config")
            .arg(config)
            .status()
            .is_ok_and(|status| status.success())
    }

    /// Chooses the copy for the next operation once `receipt` is written.
    pub fn settle(&self, request: &Request, receipt: &Receipt, config: &Path) -> io::Result<()> {
        // Refused before any script ran: it says nothing about the scripts.
        let untried = matches!(
            receipt.error,
            Some(ErrorCode::HostTimeout | ErrorCode::InvalidCommit)
        );
        let Some(current) = self.link(CURRENT) else {
            return Ok(());
        };
        if request.kind != Kind::Deploy || untried {
            return Ok(());
        }
        if receipt.outcome != Outcome::Succeeded {
            if let Some(other) = self.link(FALLBACK).filter(|other| *other != current)
                && self.usable(&other, config)
            {
                self.point(CURRENT, &other)?;
                self.point(FALLBACK, &current)?;
            }
            return Ok(());
        }
        self.point(FALLBACK, &current)?;
        if let Some(new) = request.commit.as_deref().filter(|new| *new != current)
            && self.usable(new, config)
        {
            self.point(CURRENT, new)?;
        }
        self.prune()
    }

    /// Removes the copies no link names.
    fn prune(&self) -> io::Result<()> {
        let kept = [self.link(CURRENT), self.link(FALLBACK)];
        for entry in fs::read_dir(&self.dir)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if valid_commit(&name)
                && entry.file_type()?.is_dir()
                && !kept.iter().flatten().any(|copy| *copy == name)
            {
                fs::remove_dir_all(entry.path())?;
            }
        }
        Ok(())
    }

    /// `command` through the `fallback` copy instead of `current`, when there
    /// is another copy and the command goes through the link.
    pub fn through_fallback(&self, command: &[String]) -> Option<Vec<String>> {
        let current = self.link(CURRENT)?;
        self.link(FALLBACK).filter(|other| *other != current)?;
        let link = |name| format!("{}/", self.dir.join(name).display());
        let (from, to) = (link(CURRENT), link(FALLBACK));
        let other: Vec<String> = command.iter().map(|a| a.replace(&from, &to)).collect();
        (other != command).then_some(other)
    }

    /// The current copy's daemon when it is not `running`.
    pub fn other_daemon(&self, running: &Path) -> Option<PathBuf> {
        let daemon = self.dir.join(CURRENT).join(DAEMON).canonicalize().ok()?;
        (daemon != running).then_some(daemon)
    }
}

impl CommandHost {
    /// Fetches the scripts of the release that just went live. A failure keeps
    /// the scripts in use and is said in the receipt.
    pub async fn refresh_scripts(&self, request: &Request, receipt: &mut Receipt) {
        if request.kind != Kind::Deploy || receipt.outcome != Outcome::Succeeded {
            return;
        }
        if let Err(error) = self.refresh(request).await {
            receipt.detail = bounded(&format!(
                "{}; the host keeps its previous scripts: {error}",
                receipt.detail
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{executor::execute, host::HostConfig, protocol::REQUEST_SCHEMA};
    use uuid::Uuid;

    /// A host whose release scripts are shell files: `activate` writes what
    /// the readiness file answers, `refresh` copies the release's own scripts.
    struct World {
        dir: tempfile::TempDir,
        host: CommandHost,
        scripts: Scripts,
        server: tokio::task::JoinHandle<()>,
    }
    fn commit(digit: char) -> String {
        digit.to_string().repeat(40)
    }

    impl World {
        async fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let (host, server) = crate::host::tests::ready_host(
                dir.path(),
                &format!(
                    "command_timeout_secs=30\nbuild=['sh',{0:?},'build']\nactivate=['sh',{0:?},'activate']\n\
                     rollback=['sh',{0:?},'rollback']\nrefresh=['sh',{0:?},'refresh']\nscripts_dir={1:?}",
                    dir.path().join("scripts/current/release.sh"),
                    dir.path().join("scripts"),
                ),
            )
            .await;
            let world = Self {
                scripts: Scripts::new(dir.path().join("scripts")),
                dir,
                host,
                server,
            };
            world.publish('a', "true", true);
            fs::create_dir(world.path("scripts")).unwrap();
            fs::rename(
                world.path(&format!("release-{}", commit('a'))),
                world.path(&format!("scripts/{}", commit('a'))),
            )
            .unwrap();
            world.scripts.point(CURRENT, &commit('a')).unwrap();
            world.serve('a');
            world
        }
        fn path(&self, name: &str) -> PathBuf {
            self.dir.path().join(name)
        }
        fn serve(&self, digit: char) {
            let ready =
                serde_json::json!({"database": "ok", "source_revision": commit(digit)}).to_string();
            fs::write(self.path("readiness.json"), ready).unwrap();
        }
        /// A release: its scripts run `build` first, and its daemon passes the check or not.
        fn publish(&self, digit: char, build: &str, daemon: bool) {
            let release = self.path(&format!("release-{}", commit(digit)));
            fs::create_dir(&release).unwrap();
            let root = self.dir.path().display();
            fs::write(
                release.join("release.sh"),
                format!(
                    "ready() {{ printf '{{\"database\":\"ok\",\"source_revision\":\"%s\"}}' \"$1\" > {root}/readiness.json; }}\n\
                     echo \"{digit} $1\" >> {root}/calls\n\
                     case $1 in\n build) {build};;\n activate) test ! -e {root}/unhealthy && ready \"$AQ_HOST_COMMIT\";;\n\
                     rollback) ready \"$AQ_HOST_COMMIT\";;\n refresh) cp -r {root}/release-$AQ_HOST_COMMIT {root}/scripts/$AQ_HOST_COMMIT;;\nesac\n"
                ),
            )
            .unwrap();
            let answer = if daemon { "true" } else { "false" };
            std::os::unix::fs::symlink(format!("/bin/{answer}"), release.join(DAEMON)).unwrap();
        }
        async fn deploy(&self, target: char, previous: char) -> Receipt {
            let request = Request {
                schema: REQUEST_SCHEMA.into(),
                operation_id: Uuid::new_v4(),
                kind: Kind::Deploy,
                commit: Some(commit(target)),
                previous_commit: Some(commit(previous)),
                health_timeout_secs: 0,
                requested_at_ms: 0,
                expires_at_ms: 1,
                reason: String::new(),
                worker: None,
            };
            let mut receipt = execute(&self.host, &request, &|| 0).await;
            self.host.refresh_scripts(&request, &mut receipt).await;
            self.scripts
                .settle(&request, &receipt, Path::new("host.toml"))
                .unwrap();
            receipt
        }
        fn links(&self) -> (Option<String>, Option<String>) {
            (self.scripts.link(CURRENT), self.scripts.link(FALLBACK))
        }
    }
    impl Drop for World {
        fn drop(&mut self) {
            self.server.abort();
        }
    }

    #[tokio::test]
    async fn a_release_with_broken_scripts_rolls_back_and_the_next_deploy_works() {
        let world = World::new().await;
        // b's own scripts are broken and it never becomes healthy: a's scripts carry the whole
        // operation, its rollback included, and stay.
        world.publish('b', "exit 9", true);
        fs::write(world.path("unhealthy"), "").unwrap();
        let receipt = world.deploy('b', 'a').await;
        assert_eq!(receipt.outcome, Outcome::RolledBack, "{receipt:?}");
        assert_eq!(world.links(), (Some(commit('a')), None));
        fs::remove_file(world.path("unhealthy")).unwrap();
        world.publish('c', "true", true);
        assert_eq!(world.deploy('c', 'a').await.outcome, Outcome::Succeeded);
        assert_eq!(world.links(), (Some(commit('c')), Some(commit('a'))));
        let calls = fs::read_to_string(world.path("calls")).unwrap();
        assert!(calls.lines().all(|call| call.starts_with("a ")), "{calls}");
    }

    #[tokio::test]
    async fn broken_scripts_of_a_healthy_release_cost_one_deploy() {
        let world = World::new().await;
        world.publish('b', "exit 9", true);
        assert_eq!(world.deploy('b', 'a').await.outcome, Outcome::Succeeded);
        assert_eq!(world.links(), (Some(commit('b')), Some(commit('a'))));
        world.publish('c', "true", true);
        let failed = world.deploy('c', 'b').await;
        assert_eq!(failed.error, Some(ErrorCode::BuildFailed));
        assert_eq!(world.links(), (Some(commit('a')), Some(commit('b'))));
        // The same request again runs with the copy that is known to work.
        assert_eq!(world.deploy('c', 'b').await.outcome, Outcome::Succeeded);
        assert_eq!(world.links(), (Some(commit('c')), Some(commit('a'))));
        assert!(
            !world.path(&format!("scripts/{}", commit('b'))).exists(),
            "a copy no link names is removed"
        );
    }

    #[tokio::test]
    async fn a_rollback_the_current_copy_cannot_do_is_done_by_the_fallback_copy() {
        let world = World::new().await;
        world.publish('b', "true", true);
        assert_eq!(world.deploy('b', 'a').await.outcome, Outcome::Succeeded);
        // b's copy is current and has never rolled anything back: its rollback is broken.
        let script = world.path(&format!("scripts/{}/release.sh", commit('b')));
        let text = fs::read_to_string(&script).unwrap();
        fs::write(&script, text.replace("rollback) ready", "rollback) false")).unwrap();
        world.publish('c', "true", true);
        fs::write(world.path("unhealthy"), "").unwrap();
        let receipt = world.deploy('c', 'b').await;
        assert_eq!(receipt.outcome, Outcome::RolledBack, "{receipt:?}");
        let calls = fs::read_to_string(world.path("calls")).unwrap();
        assert!(
            calls.ends_with("b activate\nb rollback\na rollback\n"),
            "{calls}"
        );
        assert_eq!(world.links(), (Some(commit('a')), Some(commit('b'))));
    }

    #[tokio::test]
    async fn a_copy_that_cannot_be_fetched_or_run_here_is_not_used() {
        let world = World::new().await;
        world.publish('b', "true", false);
        assert_eq!(world.deploy('b', 'a').await.outcome, Outcome::Succeeded);
        assert_eq!(world.links(), (Some(commit('a')), Some(commit('a'))));
        // No release to copy from: the deploy stands and says so.
        let receipt = world.deploy('c', 'b').await;
        assert_eq!(receipt.outcome, Outcome::Succeeded);
        assert!(
            receipt.well_formed()
                && receipt
                    .detail
                    .contains("the host keeps its previous scripts: refresh:"),
            "{receipt:?}"
        );
        assert_eq!(world.links(), (Some(commit('a')), Some(commit('a'))));
    }

    #[tokio::test]
    async fn a_refused_request_and_a_restart_leave_the_links_alone() {
        let world = World::new().await;
        world.publish('b', "true", true);
        world.deploy('b', 'a').await;
        let links = world.links();
        let mut request = Request {
            schema: REQUEST_SCHEMA.into(),
            operation_id: Uuid::new_v4(),
            kind: Kind::Deploy,
            commit: Some(commit('c')),
            previous_commit: None,
            health_timeout_secs: 0,
            requested_at_ms: 0,
            expires_at_ms: 0,
            reason: String::new(),
            worker: None,
        };
        let expired = execute(&world.host, &request, &|| 1).await;
        assert_eq!(expired.error, Some(ErrorCode::HostTimeout));
        let config = Path::new("host.toml");
        world.scripts.settle(&request, &expired, config).unwrap();
        request.kind = Kind::Restart;
        let restart = Receipt::new(&request, Outcome::Failed, Some(ErrorCode::ActivationFailed));
        world.scripts.settle(&request, &restart, config).unwrap();
        assert_eq!(world.links(), links);
    }

    #[test]
    fn the_daemon_hands_over_only_to_another_copy() {
        let dir = tempfile::tempdir().unwrap();
        let scripts = Scripts::new(dir.path());
        let running = dir.path().canonicalize().unwrap().join("one").join(DAEMON);
        assert_eq!(scripts.other_daemon(&running), None, "no link yet");
        for copy in ["one", "two"] {
            fs::create_dir(dir.path().join(copy)).unwrap();
            fs::write(dir.path().join(copy).join(DAEMON), "").unwrap();
        }
        scripts.point(CURRENT, "one").unwrap();
        assert_eq!(scripts.other_daemon(&running), None);
        scripts.point(CURRENT, "two").unwrap();
        let other = scripts.other_daemon(&running).unwrap();
        assert!(other.ends_with("two/aq-host-control"));
        // As the program that was handed over to, it stays.
        assert_eq!(scripts.other_daemon(&other), None);
    }

    #[test]
    fn scripts_dir_and_refresh_come_together() {
        let base = "spool_dir='/x'\nhealth_url='u'\n";
        for half in ["refresh=['true']", "scripts_dir='/s'"] {
            assert!(HostConfig::from_toml(&format!("{base}{half}")).is_err());
        }
        assert!(
            HostConfig::from_toml(&format!("{base}refresh=['true']\nscripts_dir='/s'")).is_ok()
        );
        assert!(
            HostConfig::from_toml(&format!("{base}refresh=['true']\nscripts_dir='s'")).is_err()
        );
    }
}
