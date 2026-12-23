//! Finite forge observation at the delivery adapter boundary. The caller has
//! actually squashed the local remote; this peer supplies its exact PR identity.
use aq_delivery::{
    github::{GitHubApiError, GitHubResult},
    policy::*,
};

pub(super) struct Forge {
    pub repository: GitHubRepository,
    pub task_branch: String,
    pub pull: TaskPullRequest,
}
#[async_trait::async_trait]
impl GitHubAdapter for Forge {
    async fn open_or_find(
        &self,
        _: &GitHubRepository,
        _: &str,
        _: &str,
        _: &str,
        _: &str,
    ) -> GitHubResult<PullRequest> {
        panic!("verification must not open a PR")
    }
    async fn pull_request(&self, _: &GitHubRepository, _: u64) -> GitHubResult<PullRequest> {
        panic!("unexpected forge read")
    }
    async fn checks(
        &self,
        _: &GitHubRepository,
        _: u64,
        _: Option<&[String]>,
    ) -> GitHubResult<Checks> {
        panic!("no hosted check claim in this fixture")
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
        panic!("recovery must not republish the child")
    }
    async fn close(&self, _: &GitHubRepository, _: u64) -> GitHubResult<PullRequest> {
        panic!("verification must not close a PR")
    }
    async fn delete_branch(&self, _: &GitHubRepository, _: &str) -> GitHubResult<BranchDeletion> {
        panic!("verification must preserve both revisions")
    }
    async fn base_protection(
        &self,
        repository: &GitHubRepository,
        branch: &str,
    ) -> GitHubResult<BaseProtection> {
        assert_eq!(repository, &self.repository);
        assert_eq!(branch, "main");
        Ok(BaseProtection {
            protected: true,
            required_checks: vec![],
        })
    }
    async fn merged_task_pull_request(
        &self,
        repository: &GitHubRepository,
        branch: &str,
        base: &str,
    ) -> GitHubResult<Option<TaskPullRequest>> {
        assert_eq!(repository, &self.repository);
        assert_eq!(branch, self.task_branch);
        assert_eq!(base, "main");
        Ok(Some(self.pull.clone()))
    }
    async fn delivery_pull_request(
        &self,
        _: &GitHubRepository,
        _: u64,
    ) -> GitHubResult<Option<TaskPullRequest>> {
        Err(GitHubApiError::Unconfigured)
    }
}
