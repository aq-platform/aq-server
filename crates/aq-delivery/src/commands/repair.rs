//! Evidence and forge operations for a repair of an existing pull request.
use super::*;
use crate::github::GitHubResult;
use serde::{Deserialize, Serialize};

mod checkout;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Failure {
    pub source: String,
    pub names: Vec<String>,
    pub log: String,
    pub required: Option<Vec<String>>,
}

impl Failure {
    /// Check names and red/green status alone cannot identify what failed.
    pub fn is_test_failure(&self) -> bool {
        if self.names.is_empty() || !matches!(self.source.as_str(), "pr_checks" | "merge_group") {
            return false;
        }
        let log = self.log.to_ascii_lowercase();
        let infrastructure = [
            "no space left on device",
            "runner lost",
            "runner was shut down",
            "failed to download",
            "failed to fetch",
            "failed to pull image",
            "could not resolve host",
            "connection refused",
            "network is unreachable",
            "missing capability",
            "setup failed",
            "permission denied",
        ];
        !infrastructure.iter().any(|pattern| log.contains(pattern))
            && log.lines().any(|line| {
                let line = line.trim();
                line.starts_with("fail [")
                    || line.contains(" fail [") && line.starts_with("try ")
                    || line.contains("panicked at") && line.starts_with("thread '")
                    || line.contains("test result: failed")
                    || line.starts_with("failed ") && line.contains("::")
                    || line.starts_with("--- fail:")
                    || line.starts_with("not ok ")
                        && line[7..].starts_with(|c: char| c.is_ascii_digit())
                    || line.starts_with("test suites:") && line.contains(" failed")
                    || line.starts_with("failed tests:")
                    || line.starts_with("assertionerror:")
                    || line.starts_with("error[e") && line.contains(']')
                    || line.starts_with("failure:") && line.contains("assert")
            })
    }
}

impl Delivery {
    /// Verify the original branch and destination and respect forge-side draft holds.
    pub async fn repair_pr(
        &self,
        target: &DeliveryTarget,
        task: Uuid,
        number: u64,
    ) -> GitHubResult<Option<crate::TaskPullRequest>> {
        let reference = task_branch(task);
        let Some(pr) = self.task_pull_request(target, number).await? else {
            return Ok(None);
        };
        if pr.pull_request.number != number
            || pr.pull_request.state != PullRequestState::Open
            || pr.pull_request.base_branch != target.default_branch
            || pr.head_branch != short(&reference)
            || self
                .github
                .branch_has_draft(&target.github, &reference)
                .await?
        {
            return Ok(None);
        }
        Ok(Some(pr))
    }

    pub async fn repair_checks(
        &self,
        target: &DeliveryTarget,
        (number, head): (u64, &str),
        required: Option<&[String]>,
        log_bytes: u64,
    ) -> GitHubResult<Option<Failure>> {
        let checks = self.github.checks(&target.github, number, required).await?;
        if checks.state != ChecksState::Failed
            || checks.pull_request.number != number
            || checks.pull_request.state != PullRequestState::Open
            || checks.pull_request.base_branch != target.default_branch
            || checks.pull_request.head_sha != head
        {
            return Ok(None);
        }
        let log = self
            .github
            .failed_check_log(&target.github, head, &checks.failed, log_bytes)
            .await?
            .unwrap_or_default();
        Ok(Some(Failure {
            source: "pr_checks".into(),
            names: checks.failed,
            log,
            required: required.map(<[String]>::to_vec),
        }))
    }

    pub async fn flag_repair(
        &self,
        target: &DeliveryTarget,
        number: u64,
        repair: Uuid,
        message: &str,
    ) -> GitHubResult<()> {
        self.github
            .repair_finding(&target.github, number, repair, message)
            .await
    }
}

/// Conservative review signal for test/CI deletions, changes to assertions
/// and newly disabled or skipped coverage. Report paths, not patch contents.
pub fn test_changes(patch: &[u8]) -> Vec<String> {
    let mut paths = std::collections::BTreeSet::new();
    let mut path = "";
    let mut test_file = false;
    let mut ci_file = false;
    for line in patch
        .split(|&byte| byte == b'\n')
        .filter_map(|line| std::str::from_utf8(line).ok())
    {
        if let Some(header) = line.strip_prefix("diff --git ") {
            let header = header.trim_matches('"');
            path = header
                .split_once(" b/")
                .or_else(|| header.split_once("\" \"b/"))
                .map_or(header, |(_, target)| target);
            let lower = path.to_ascii_lowercase();
            test_file = lower
                .split('/')
                .any(|part| matches!(part, "test" | "tests" | "spec" | "specs" | "__tests__"))
                || [
                    "test_",
                    "_test.",
                    ".test.",
                    ".spec.",
                    "test.java",
                    "test.kt",
                ]
                .iter()
                .any(|pattern| lower.contains(pattern));
            ci_file = lower.starts_with(".github/workflows/") || lower.ends_with("nextest.toml");
        } else if !path.is_empty()
            && (line.starts_with("deleted file") && (test_file || ci_file)
                || line.starts_with('-')
                    && !line.starts_with("---")
                    && (test_file
                        || ci_file
                        || [
                            "assert",
                            "#[test",
                            "#[tokio::test",
                            "@test",
                            "def test_",
                            "fn test_",
                            "func Test",
                            "it(",
                            "test(",
                            "expect(",
                            "panic!",
                            "runs-on:",
                        ]
                        .iter()
                        .any(|pattern| line.contains(pattern)))
                || line.starts_with('+')
                    && !line.starts_with("+++")
                    && (ci_file
                        || [
                            "#[ignore",
                            "#[cfg(",
                            "pytest.mark.skip",
                            "unittest.skip",
                            "t.skip(",
                            ".skip(",
                            "skipif(",
                            "@skip",
                            "xit(",
                            "xdescribe(",
                            "disabled(",
                            "@disabled",
                            "--skip",
                            "|| true",
                        ]
                        .iter()
                        .any(|pattern| line.to_ascii_lowercase().contains(pattern))))
        {
            paths.insert(path.chars().filter(|c| !c.is_control()).take(200).collect());
        }
    }
    paths.into_iter().take(20).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_check_failure_by_evidence() {
        for (source, log, expected) in [
            ("pr_checks", "FAIL [0.001s] tests::repair", true),
            (
                "merge_group",
                "thread 'unit' panicked at src/lib.rs:10",
                true,
            ),
            ("merge_group", "error[E0308]: mismatched types", true),
            (
                "pr_checks",
                "setup failed\nFAIL [0.001s] tests::repair",
                false,
            ),
            (
                "pr_checks",
                "FAIL [0.001s] tests::repair: no space left on device",
                false,
            ),
            ("pr_checks", "Process completed with exit code 1", false),
            ("policy", "FAIL [0.001s] tests::repair", false),
            ("owner_pause", "FAIL [0.001s] tests::repair", false),
        ] {
            let failure = Failure {
                source: source.into(),
                names: vec!["tests".into()],
                log: log.into(),
                required: None,
            };
            assert_eq!(failure.is_test_failure(), expected, "{source} / {log}");
        }
    }

    #[test]
    fn flags_removed_weakened_and_skipped_tests() {
        let patch = b"diff --git a/tests/policy.rs b/tests/policy.rs\ndeleted file mode 100644\n\
            diff --git a/src/main.rs b/src/main.rs\n-    assert_eq!(expected, actual);\n+    assert!(true);\n\
            diff --git a/src/data.rs b/src/data.rs\n-#[test]\n+#[test]\n+#[ignore]\n\
            diff --git a/.github/workflows/ci.yml b/.github/workflows/ci.yml\n+    continue-on-error: true\n\
            diff --git a/src/config.rs b/src/config.rs\n-const VALUE: usize = 3;\n+const VALUE: usize = 4;\n";
        assert_eq!(
            test_changes(patch),
            [
                ".github/workflows/ci.yml",
                "src/data.rs",
                "src/main.rs",
                "tests/policy.rs"
            ]
        );
    }
}
