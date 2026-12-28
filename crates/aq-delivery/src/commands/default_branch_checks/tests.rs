//! A forge failure of the default-branch read keeps GitHub's class and
//! sanitized reason; only a real aq-git failure reads as aq-git transport
//! (task 1017809c).
use super::*;
use crate::{
    BranchDeletion, Checks, GitHubAdapter, GitHubRepository, MergeMethod, MergeOutcome,
    PullRequest, QueueWait, UnconfiguredGitHub,
    commands::{GitFailure, GitPort, GitTarget, RefDeletion, RefPublication, RetainedRef},
    github::{GitHubApiError, GitHubResult},
};
use std::sync::Arc;

/// aq-git: the default-branch read never calls it.
struct NoGit;
#[async_trait::async_trait]
impl GitPort for NoGit {
    async fn retain_ref(&self, _: Uuid, _: &GitTarget, _: &str) -> Result<RetainedRef, GitFailure> {
        panic!("the default-branch read makes no aq-git call")
    }
    async fn publish_ref(
        &self,
        _: Uuid,
        _: &GitTarget,
        _: &str,
        _: Option<&str>,
        _: Option<&str>,
    ) -> Result<RefPublication, GitFailure> {
        panic!("the default-branch read makes no aq-git call")
    }
    async fn delete_ref(
        &self,
        _: Uuid,
        _: &GitTarget,
        _: &str,
        _: Option<&str>,
    ) -> Result<RefDeletion, GitFailure> {
        panic!("the default-branch read makes no aq-git call")
    }
    async fn delete_central_ref(
        &self,
        _: Uuid,
        _: &GitTarget,
        _: &str,
        _: Option<&str>,
    ) -> Result<RefDeletion, GitFailure> {
        panic!("the default-branch read makes no aq-git call")
    }
}

/// A forge whose default-branch read fails with one scripted error.
struct FailingForge(GitHubApiError);
fn unused<T>() -> GitHubResult<T> {
    panic!("only the default-branch read is expected")
}
#[async_trait::async_trait]
impl GitHubAdapter for FailingForge {
    async fn open_or_find(
        &self,
        _: &GitHubRepository,
        _: &str,
        _: &str,
        _: &str,
        _: &str,
    ) -> GitHubResult<PullRequest> {
        unused()
    }
    async fn pull_request(&self, _: &GitHubRepository, _: u64) -> GitHubResult<PullRequest> {
        unused()
    }
    async fn checks(
        &self,
        _: &GitHubRepository,
        _: u64,
        _: Option<&[String]>,
    ) -> GitHubResult<Checks> {
        unused()
    }
    async fn merge(
        &self,
        _: &GitHubRepository,
        _: u64,
        _: MergeMethod,
        _: &str,
        _: &str,
        _: QueueWait<'_>,
    ) -> GitHubResult<MergeOutcome> {
        unused()
    }
    async fn close(&self, _: &GitHubRepository, _: u64) -> GitHubResult<PullRequest> {
        unused()
    }
    async fn delete_branch(&self, _: &GitHubRepository, _: &str) -> GitHubResult<BranchDeletion> {
        unused()
    }
    async fn default_branch_checks(
        &self,
        _: &GitHubRepository,
        _: &str,
    ) -> GitHubResult<HeadChecks> {
        Err(self.0.clone())
    }
}

fn target() -> DeliveryTarget {
    DeliveryTarget {
        git: GitTarget {
            repository_id: Uuid::new_v4(),
            binding_generation: 1,
        },
        github: GitHubRepository {
            owner: "aq-platform".into(),
            name: "aq-server".into(),
        },
        default_branch: "main".into(),
    }
}

/// The error `observe_default_branch` reports over `github`. A forge failure
/// returns before the database, so the pool never connects.
async fn observe(github: Arc<dyn GitHubAdapter>) -> DeliveryError {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy_with(sqlx::postgres::PgConnectOptions::new());
    Delivery::new(Arc::new(NoGit), github)
        .observe_default_branch(&pool, Uuid::new_v4(), &target(), 1)
        .await
        .expect_err("the forge read fails")
}

/// The class and displayed text of a forge failure, which must not read as aq-git.
async fn forge_failure(error: GitHubApiError) -> (&'static str, String) {
    let error = observe(Arc::new(FailingForge(error))).await;
    let text = error.to_string();
    assert!(!text.contains("aq-git"), "{text}");
    assert!(!matches!(error, DeliveryError::Transport), "{error:?}");
    let class = error.forge_class().expect("a forge failure");
    (class, text)
}

#[tokio::test]
async fn a_forge_network_failure_keeps_its_class_and_reason() {
    let (class, text) = forge_failure(GitHubApiError::Transport(
        "error sending request: dns error: failed to lookup address information".into(),
    ))
    .await;
    assert_eq!(class, "github_transport");
    assert!(text.contains("github_transport"), "{text}");
    assert!(text.contains("dns error"), "{text}");
}

#[tokio::test]
async fn a_forge_auth_failure_keeps_its_status_and_message() {
    for status in [401, 403] {
        let (class, text) = forge_failure(GitHubApiError::Status {
            status,
            message: "Bad credentials".into(),
        })
        .await;
        assert_eq!(class, "github_status");
        assert!(
            text.contains(&format!("{status}: Bad credentials")),
            "{text}"
        );
    }
}

#[tokio::test]
async fn a_forge_rate_limit_hold_reports_the_hold() {
    let reset_at = chrono::DateTime::from_timestamp(1_800_000_000, 0);
    let (class, text) = forge_failure(GitHubApiError::Retryable { reset_at }).await;
    assert_eq!(class, "retryable");
    assert!(text.contains("quota hold"), "{text}");
    assert!(text.contains("2027-01-15"), "{text}");
}

#[tokio::test]
async fn an_unconfigured_github_app_reports_github_unconfigured() {
    let error = observe(Arc::new(UnconfiguredGitHub)).await;
    assert_eq!(error.forge_class(), Some("github_unconfigured"));
    let text = error.to_string();
    assert!(text.contains("github_unconfigured"), "{text}");
    assert!(!text.contains("aq-git"), "{text}");
}

#[tokio::test]
async fn a_forge_reason_never_carries_credentials() {
    // Built at runtime so no credential-shaped literal is in the source.
    let token = format!("{}{}", "ghs_", "0123456789abcdefghijABCDEFGHIJ");
    let bearer = format!("{}{}", "Zx9Yw8Vu7", "Ts6Rq5Po4");
    let (_, text) = forge_failure(GitHubApiError::Status {
        status: 401,
        message: format!("token {token} rejected; sent Bearer {bearer}"),
    })
    .await;
    assert!(!text.contains(&token), "{text}");
    assert!(!text.contains(&bearer), "{text}");
    assert!(text.contains("[redacted]"), "{text}");
    let (_, text) = forge_failure(GitHubApiError::Transport(format!(
        "connect error\nAuthorization: token {token}"
    )))
    .await;
    assert!(!text.contains(&token), "{text}");
    // A long reason is bounded.
    let (_, text) = forge_failure(GitHubApiError::Status {
        status: 502,
        message: "x".repeat(10_000),
    })
    .await;
    assert!(text.len() < 1_024, "{}", text.len());
}

#[tokio::test]
async fn a_genuine_aq_git_transport_failure_still_reads_as_aq_git() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("aq-git.sock");
    let error =
        crate::protocol::exchange_within(&missing, b"{}\n", std::time::Duration::from_secs(1))
            .await
            .expect_err("no aq-git listens");
    assert!(matches!(error, DeliveryError::Transport), "{error:?}");
    assert!(error.to_string().contains("aq-git transport"), "{error}");
    assert_eq!(error.forge_class(), None);
    assert_eq!(
        crate::main_sync::source_failure(&error),
        aq_role_settings::refusals::SourceFailure::GitTransport
    );
}
