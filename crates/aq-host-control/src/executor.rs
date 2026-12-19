//! The host's sequence for one request. It is written against [`Steps`], so the
//! order, the rollback and the receipt it leaves are tested without a service
//! manager.
//!
//! A deploy builds, migrates, activates the new build and waits for it to
//! answer as that commit. If activation fails or it does not become healthy in
//! time, the previous build is restored, and the receipt says
//! `rolled_back` with the typed error. A step before activation that fails
//! changes nothing, so it needs no rollback. A restart is a restart step and a
//! wait for health; there is no earlier build to go back to.
use crate::protocol::{
    ErrorCode, Kind, Outcome, RECEIPT_SCHEMA, Receipt, Request, bounded, valid_commit,
};
use crate::rollout::RolloutFailure;
use async_trait::async_trait;
use std::time::Duration;

/// What the host can do. Each step's error is the text it leaves in the receipt.
#[async_trait]
pub trait Steps: Send + Sync {
    /// Builds or fetches `commit`; the running build is untouched.
    async fn build(&self, request: &Request, commit: &str) -> Result<(), String>;
    /// Runs the schema migrations `commit` needs, if the host does so apart from boot.
    async fn migrate(&self, request: &Request, commit: &str) -> Result<(), String>;
    /// Makes `commit` the build the service runs and restarts the service. It
    /// returns once the old process has stopped.
    async fn activate(&self, request: &Request, commit: &str) -> Result<(), String>;
    /// Restarts the service on the build it already runs; returns once the old
    /// process has stopped.
    async fn restart(&self, request: &Request) -> Result<(), String>;
    /// Makes the previous build the one the service runs and restarts it.
    async fn rollback(&self, request: &Request) -> Result<(), String>;
    /// Waits up to `timeout` for the server to answer its readiness check, as
    /// `expect` when one is named. False on timeout.
    async fn healthy(&self, expect: Option<&str>, timeout: Duration) -> bool;
    /// The supervisor rollout failure the first failed step since the last
    /// call left, if any (see [`crate::rollout`]). Taking it clears it.
    fn take_rollout_failure(&self) -> Option<RolloutFailure> {
        None
    }
}

fn finish(
    request: &Request,
    outcome: Outcome,
    error: Option<ErrorCode>,
    detail: &str,
    commit: Option<String>,
    now_ms: i64,
) -> Receipt {
    Receipt {
        schema: RECEIPT_SCHEMA.into(),
        operation_id: request.operation_id,
        outcome,
        error,
        detail: bounded(detail),
        commit,
        finished_at_ms: now_ms,
        rollout: None,
    }
}

/// Carries out `request` and returns the receipt to write. A receipt that is
/// not a success carries the supervisor rollout failure a step left.
pub async fn execute(
    steps: &dyn Steps,
    request: &Request,
    now_ms: &(dyn Fn() -> i64 + Sync),
) -> Receipt {
    // Nothing an earlier request left may reach this receipt.
    let _ = steps.take_rollout_failure();
    let mut receipt = run(steps, request, now_ms).await;
    if receipt.outcome != Outcome::Succeeded {
        receipt.rollout = steps.take_rollout_failure();
    }
    receipt
}

async fn run(steps: &dyn Steps, request: &Request, now_ms: &(dyn Fn() -> i64 + Sync)) -> Receipt {
    let fail = |code: ErrorCode, detail: &str| {
        finish(request, Outcome::Failed, Some(code), detail, None, now_ms())
    };
    let timeout = Duration::from_secs(request.health_timeout_secs);
    if now_ms() > request.expires_at_ms {
        return fail(
            ErrorCode::HostTimeout,
            "the request expired before the host started it",
        );
    }
    match request.kind {
        Kind::Restart => {
            if let Err(e) = steps.restart(request).await {
                return fail(ErrorCode::ActivationFailed, &e);
            }
            if !steps.healthy(None, timeout).await {
                return fail(
                    ErrorCode::HealthCheckFailed,
                    "the server was not healthy after the restart",
                );
            }
            finish(
                request,
                Outcome::Succeeded,
                None,
                "restarted",
                None,
                now_ms(),
            )
        }
        Kind::Deploy => {
            let Some(commit) = request.commit.as_deref().filter(|c| valid_commit(c)) else {
                return fail(
                    ErrorCode::InvalidCommit,
                    "the request names no valid commit",
                );
            };
            if let Err(e) = steps.build(request, commit).await {
                return fail(ErrorCode::BuildFailed, &e);
            }
            if let Err(e) = steps.migrate(request, commit).await {
                return fail(ErrorCode::MigrationFailed, &e);
            }
            let (cause, detail) = match steps.activate(request, commit).await {
                Err(e) => (ErrorCode::ActivationFailed, e),
                Ok(()) if steps.healthy(Some(commit), timeout).await => {
                    let commit = Some(commit.to_string());
                    return finish(
                        request,
                        Outcome::Succeeded,
                        None,
                        "deployed",
                        commit,
                        now_ms(),
                    );
                }
                Ok(()) => (
                    ErrorCode::HealthCheckFailed,
                    format!(
                        "the server was not healthy as {commit} within {} s",
                        timeout.as_secs()
                    ),
                ),
            };
            let previous = request.previous_commit.clone().filter(|c| valid_commit(c));
            let restored = match steps.rollback(request).await {
                Ok(()) => steps.healthy(previous.as_deref(), timeout).await,
                Err(_) => false,
            };
            if restored {
                finish(
                    request,
                    Outcome::RolledBack,
                    Some(cause),
                    &detail,
                    previous,
                    now_ms(),
                )
            } else {
                let detail = format!("{detail}; the rollback did not restore a healthy server");
                fail(ErrorCode::RollbackFailed, &detail)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::REQUEST_SCHEMA;
    use std::sync::Mutex;
    use uuid::Uuid;

    const NEW: &str = "1111111111111111111111111111111111111111";
    const OLD: &str = "2222222222222222222222222222222222222222";

    /// Records each step and fails the ones it is told to.
    #[derive(Default)]
    struct Fake {
        calls: Mutex<Vec<String>>,
        fail: Vec<&'static str>,
        /// The commit the "server" answers as after each activation.
        unhealthy: Vec<Option<String>>,
    }
    impl Fake {
        fn step(&self, name: &str) -> Result<(), String> {
            self.calls.lock().unwrap().push(name.to_string());
            if self.fail.contains(&name) {
                Err(format!("{name} broke"))
            } else {
                Ok(())
            }
        }
        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }
    #[async_trait]
    impl Steps for Fake {
        async fn build(&self, _: &Request, _: &str) -> Result<(), String> {
            self.step("build")
        }
        async fn migrate(&self, _: &Request, _: &str) -> Result<(), String> {
            self.step("migrate")
        }
        async fn activate(&self, _: &Request, _: &str) -> Result<(), String> {
            self.step("activate")
        }
        async fn restart(&self, _: &Request) -> Result<(), String> {
            self.step("restart")
        }
        async fn rollback(&self, _: &Request) -> Result<(), String> {
            self.step("rollback")
        }
        async fn healthy(&self, expect: Option<&str>, _: Duration) -> bool {
            self.calls
                .lock()
                .unwrap()
                .push(format!("healthy:{}", expect.unwrap_or("any")));
            !self.unhealthy.contains(&expect.map(str::to_string))
        }
    }

    fn request(kind: Kind) -> Request {
        Request {
            schema: REQUEST_SCHEMA.into(),
            operation_id: Uuid::from_u128(1),
            kind,
            commit: (kind == Kind::Deploy).then(|| NEW.to_string()),
            previous_commit: Some(OLD.to_string()),
            health_timeout_secs: 30,
            requested_at_ms: 1_000,
            expires_at_ms: 10_000,
            reason: "merged fixes".into(),
        }
    }
    async fn run(fake: &Fake, kind: Kind) -> Receipt {
        execute(fake, &request(kind), &|| 2_000).await
    }

    #[tokio::test]
    async fn a_healthy_deploy_builds_migrates_activates_and_reports_the_commit() {
        let fake = Fake::default();
        let receipt = run(&fake, Kind::Deploy).await;
        assert_eq!(
            fake.calls(),
            ["build", "migrate", "activate", &format!("healthy:{NEW}")]
        );
        assert_eq!(receipt.outcome, Outcome::Succeeded);
        assert_eq!(receipt.error, None);
        assert_eq!(receipt.commit.as_deref(), Some(NEW));
        assert!(receipt.well_formed());
    }

    #[tokio::test]
    async fn a_failing_health_check_rolls_back_to_the_previous_build() {
        let fake = Fake {
            unhealthy: vec![Some(NEW.into())],
            ..Fake::default()
        };
        let receipt = run(&fake, Kind::Deploy).await;
        assert_eq!(
            fake.calls(),
            [
                "build",
                "migrate",
                "activate",
                &format!("healthy:{NEW}"),
                "rollback",
                &format!("healthy:{OLD}")
            ]
        );
        assert_eq!(receipt.outcome, Outcome::RolledBack);
        assert_eq!(receipt.error, Some(ErrorCode::HealthCheckFailed));
        assert_eq!(
            receipt.commit.as_deref(),
            Some(OLD),
            "the previous build runs again"
        );
        assert!(receipt.well_formed());
    }

    #[tokio::test]
    async fn a_failed_activation_also_rolls_back_and_a_failed_rollback_is_typed() {
        let fake = Fake {
            fail: vec!["activate"],
            ..Fake::default()
        };
        let receipt = run(&fake, Kind::Deploy).await;
        assert_eq!(receipt.outcome, Outcome::RolledBack);
        assert_eq!(receipt.error, Some(ErrorCode::ActivationFailed));
        assert_eq!(fake.calls().last().unwrap(), &format!("healthy:{OLD}"));

        for fake in [
            Fake {
                fail: vec!["rollback"],
                unhealthy: vec![Some(NEW.into())],
                ..Fake::default()
            },
            Fake {
                unhealthy: vec![Some(NEW.into()), Some(OLD.into())],
                ..Fake::default()
            },
        ] {
            let receipt = run(&fake, Kind::Deploy).await;
            assert_eq!(receipt.outcome, Outcome::Failed);
            assert_eq!(receipt.error, Some(ErrorCode::RollbackFailed));
            assert!(receipt.detail.contains("rollback did not restore"));
            assert!(receipt.well_formed());
        }
    }

    #[tokio::test]
    async fn a_step_before_activation_fails_without_touching_the_running_build() {
        for (step, code) in [
            ("build", ErrorCode::BuildFailed),
            ("migrate", ErrorCode::MigrationFailed),
        ] {
            let fake = Fake {
                fail: vec![step],
                ..Fake::default()
            };
            let receipt = run(&fake, Kind::Deploy).await;
            assert_eq!(receipt.outcome, Outcome::Failed);
            assert_eq!(receipt.error, Some(code));
            assert_eq!(receipt.detail, format!("{step} broke"));
            assert!(
                !fake
                    .calls()
                    .iter()
                    .any(|c| c == "activate" || c == "rollback")
            );
        }
    }

    #[tokio::test]
    async fn a_restart_restarts_and_waits_for_health_and_never_rolls_back() {
        let fake = Fake::default();
        let receipt = run(&fake, Kind::Restart).await;
        assert_eq!(fake.calls(), ["restart", "healthy:any"]);
        assert_eq!(receipt.outcome, Outcome::Succeeded);

        let sick = Fake {
            unhealthy: vec![None],
            ..Fake::default()
        };
        let receipt = run(&sick, Kind::Restart).await;
        assert_eq!(receipt.error, Some(ErrorCode::HealthCheckFailed));
        assert!(!sick.calls().contains(&"rollback".to_string()));
        let broken = Fake {
            fail: vec!["restart"],
            ..Fake::default()
        };
        assert_eq!(
            run(&broken, Kind::Restart).await.error,
            Some(ErrorCode::ActivationFailed)
        );
    }

    #[tokio::test]
    async fn an_expired_request_or_a_bad_commit_runs_nothing() {
        let fake = Fake::default();
        let mut late = request(Kind::Restart);
        late.expires_at_ms = 1_500;
        let receipt = execute(&fake, &late, &|| 2_000).await;
        assert_eq!(receipt.error, Some(ErrorCode::HostTimeout));
        let mut bad = request(Kind::Deploy);
        bad.commit = Some("main".into());
        let receipt = execute(&fake, &bad, &|| 2_000).await;
        assert_eq!(receipt.error, Some(ErrorCode::InvalidCommit));
        assert!(fake.calls().is_empty());
    }
}
