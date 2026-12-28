use super::*;
mod private;
// An empty set allows any producer. A nonempty set requires each listed App.
type RequiredChecks = BTreeMap<String, BTreeSet<u64>>;
type ReportedChecks = BTreeMap<String, BTreeMap<Option<u64>, ChecksState>>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Evidence {
    PullRequest,
    ProtectedCommit,
    PrivateCommit,
}

struct BasePolicy {
    required: RequiredChecks,
    merge_queue: bool,
    protected: bool,
    head: Option<String>,
}

/// Required CI observed on the current protected branch commit.
pub enum ProtectedChecks {
    Passed(Vec<String>),
    Failed(Vec<String>),
    Pending,
    NoRequiredChecks,
    Unprotected,
    HeadMoved,
}

impl GitHubApp {
    pub async fn protected_checks(
        &self,
        repo: &GitHubRepository,
        base: &str,
        head: &str,
    ) -> GitHubResult<ProtectedChecks> {
        let head = commit_sha(head)?;
        let session = Session::new(self, repo).await?;
        let policy = session.base_policy(short_branch(base)?).await?;
        if !policy.protected {
            return Ok(ProtectedChecks::Unprotected);
        }
        let current = policy.head.as_deref().ok_or_else(|| {
            GitHubApiError::Protocol("protected branch response omitted its head".into())
        })?;
        if current != head {
            return Ok(ProtectedChecks::HeadMoved);
        }
        if policy.required.is_empty() {
            return Ok(ProtectedChecks::NoRequiredChecks);
        }
        // A PR fast gate may count skipped jobs as passing. This read needs
        // successful required runs on the published commit itself.
        let reports = session.read_checks(head, Evidence::ProtectedCommit).await?;
        let (state, failed, _) = evaluate(&policy.required, &reports);
        Ok(match state {
            ChecksState::Passed => ProtectedChecks::Passed(policy.required.into_keys().collect()),
            ChecksState::Failed => ProtectedChecks::Failed(failed),
            _ => ProtectedChecks::Pending,
        })
    }
}

impl Session<'_> {
    /// Required check names and their App pins from rulesets and classic protection.
    pub(super) async fn required_checks(&self, base: &str) -> GitHubResult<RequiredChecks> {
        Ok(self.base_rules(base).await?.0)
    }
    /// [`Session::required_checks`], and whether a rule requires a merge queue.
    pub(super) async fn base_rules(&self, base: &str) -> GitHubResult<(RequiredChecks, bool)> {
        let policy = self.base_policy(base).await?;
        Ok((policy.required, policy.merge_queue))
    }

    async fn base_policy(&self, base: &str) -> GitHubResult<BasePolicy> {
        let mut required = RequiredChecks::new();
        let rules = self
            .pages(&format!("/rules/branches/{base}"), |v| array(v, None))
            .await?;
        apply_rules(&mut required, &rules);
        let merge_queue = rules.iter().any(|r| r["type"] == "merge_queue");
        let branch: Value = self
            .call(ApiRequest::new(Method::GET, &format!("/branches/{base}")))
            .await?;
        apply_branch_protection(&mut required, &branch);
        Ok(BasePolicy {
            required,
            merge_queue,
            protected: branch["protected"] == true || !rules.is_empty(),
            head: branch["commit"]["sha"].as_str().map(str::to_owned),
        })
    }

    /// Whether `base` is protected by classic branch protection or an active
    /// ruleset rule, and the check names they require.
    pub(super) async fn protection(&self, base: &str) -> GitHubResult<BaseProtection> {
        let policy = self.base_policy(base).await?;
        Ok(BaseProtection {
            protected: policy.protected,
            required_checks: policy.required.into_keys().collect(),
        })
    }

    pub(super) async fn protected_branch_checks(
        &self,
        branch: &str,
    ) -> GitHubResult<crate::default_branch_checks::HeadChecks> {
        let rules = self
            .pages(&format!("/rules/branches/{branch}"), |v| array(v, None))
            .await?;
        let branch: Value = self
            .call(ApiRequest::new(Method::GET, &format!("/branches/{branch}")))
            .await?;
        if branch["protected"] != true && rules.is_empty() {
            return Err(GitHubApiError::Protocol(
                "the base is no longer protected".into(),
            ));
        }
        let head = branch["commit"]["sha"]
            .as_str()
            .ok_or_else(|| GitHubApiError::Protocol("branch without a head".into()))?;
        let mut required = RequiredChecks::new();
        apply_rules(&mut required, &rules);
        apply_branch_protection(&mut required, &branch);
        let reported = self.reported_checks(commit_sha(head)?).await?;
        let (required_state, mut failing, _) = evaluate(&required, &reported);
        let (reported_state, reported_failing, _) = evaluate(&BTreeMap::new(), &reported);
        failing.extend(reported_failing);
        failing.sort_unstable();
        failing.dedup();
        Ok(crate::default_branch_checks::HeadChecks {
            head: head.to_owned(),
            state: worst_state([required_state, reported_state].into_iter()),
            failing,
        })
    }

    /// The ids and pages (`html_url`) of the failed check runs on `sha` named
    /// in `names`, by name. A GitHub Actions check run's id is its job's id.
    pub(super) async fn failed_runs(
        &self,
        sha: &str,
        names: &[String],
    ) -> GitHubResult<BTreeMap<String, (u64, Option<String>)>> {
        let runs = self
            .pages(&format!("/commits/{sha}/check-runs"), |v| {
                array(v, Some("check_runs"))
            })
            .await?;
        let mut failed = BTreeMap::new();
        for run in runs {
            let broken = run["status"] == "completed"
                && !matches!(
                    run["conclusion"].as_str(),
                    Some("success" | "neutral" | "skipped") | None
                );
            if let (true, Some(name), Some(id)) = (broken, run["name"].as_str(), run["id"].as_u64())
                && names.iter().any(|n| n == name)
            {
                let page = run["html_url"].as_str().map(str::to_owned);
                failed.entry(name.to_string()).or_insert((id, page));
            }
        }
        Ok(failed)
    }

    /// Check runs and commit statuses on `sha`, grouped by name and App.
    pub(super) async fn reported_checks(&self, sha: &str) -> GitHubResult<ReportedChecks> {
        self.read_checks(sha, Evidence::PullRequest).await
    }

    async fn read_checks(&self, sha: &str, evidence: Evidence) -> GitHubResult<ReportedChecks> {
        let allow_skipped = evidence == Evidence::PullRequest;
        let mut reported = ReportedChecks::new();
        let runs = self
            .pages(&format!("/commits/{sha}/check-runs"), |v| {
                array(v, Some("check_runs"))
            })
            .await?;
        for run in runs {
            record_run(&mut reported, &run, sha, allow_skipped)?;
            if evidence == Evidence::PrivateCommit
                && run["status"] == "completed"
                && run["conclusion"] == "skipped"
            {
                return Err(GitHubApiError::ChecksUnavailable(
                    "A GitHub Actions check was skipped. Run all CI jobs on the PR head.",
                ));
            }
        }
        let statuses = self
            .pages(&format!("/commits/{sha}/status"), |v| {
                if !allow_skipped && v["sha"].as_str() != Some(sha) {
                    return Err(GitHubApiError::Protocol(
                        "combined status does not name the requested commit".into(),
                    ));
                }
                array(v, Some("statuses"))
            })
            .await?;
        for status in statuses {
            let Some(name) = status["context"].as_str() else {
                return Err(GitHubApiError::Protocol(
                    "commit status without a context".into(),
                ));
            };
            let state = match status["state"].as_str() {
                Some("success") => ChecksState::Passed,
                Some("failure" | "error") => ChecksState::Failed,
                _ => ChecksState::Pending,
            };
            // The combined status response supplies no GitHub App identity.
            record(&mut reported, name, None, state);
        }
        Ok(reported)
    }
}

fn record_run(
    reported: &mut ReportedChecks,
    run: &Value,
    sha: &str,
    allow_skipped: bool,
) -> GitHubResult<()> {
    if !allow_skipped && run["head_sha"].as_str() != Some(sha) {
        return Err(GitHubApiError::Protocol(
            "required check run does not name the requested commit".into(),
        ));
    }
    let Some(name) = run["name"].as_str() else {
        return Err(GitHubApiError::Protocol("check run without a name".into()));
    };
    // A skipped push job supplies no strict evidence. A successful merge-group
    // run for this name and App can still satisfy the requirement; skipped-only
    // requirements remain missing (pending), and real failures still dominate.
    if !allow_skipped && run["status"] == "completed" && run["conclusion"] == "skipped" {
        return Ok(());
    }
    let state = match (run["status"].as_str(), run["conclusion"].as_str()) {
        (Some("completed"), Some("success")) => ChecksState::Passed,
        (Some("completed"), Some("neutral" | "skipped")) if allow_skipped => ChecksState::Passed,
        (Some("completed"), Some(_)) => ChecksState::Failed,
        _ => ChecksState::Pending,
    };
    record(reported, name, run["app"]["id"].as_u64(), state);
    Ok(())
}

/// The array at `key` (or the body itself).
pub(super) fn array(v: Value, key: Option<&str>) -> GitHubResult<Vec<Value>> {
    let v = match key {
        Some(key) => v.get(key).cloned().unwrap_or(Value::Null),
        None => v,
    };
    match v {
        Value::Array(items) => Ok(items),
        _ => Err(GitHubApiError::Protocol("expected a list".into())),
    }
}
fn require_check(required: &mut RequiredChecks, check: &Value, app_field: &str) {
    if let Some(name) = check["context"].as_str() {
        let app_id = check[app_field].as_u64().filter(|id| *id > 0);
        required.entry(name.to_string()).or_default().extend(app_id);
    }
}

fn severity(state: ChecksState) -> u8 {
    match state {
        ChecksState::Passed => 0,
        ChecksState::Pending => 1,
        ChecksState::Failed => 2,
    }
}

/// Repeated reports from the same producer keep the worse state.
fn record(reported: &mut ReportedChecks, name: &str, app_id: Option<u64>, state: ChecksState) {
    reported
        .entry(name.to_string())
        .or_default()
        .entry(app_id)
        .and_modify(|current| {
            if severity(state) > severity(*current) {
                *current = state;
            }
        })
        .or_insert(state);
}

fn worst_state(states: impl Iterator<Item = ChecksState>) -> ChecksState {
    states
        .max_by_key(|state| severity(*state))
        .unwrap_or(ChecksState::Pending)
}

/// Missing reports from a required App stay pending.
pub(super) fn evaluate(
    required: &RequiredChecks,
    reported: &ReportedChecks,
) -> (
    ChecksState,
    Vec<String>,
    Option<crate::policy::CheckProgress>,
) {
    let counted: Vec<(&str, ChecksState)> = if required.is_empty() {
        reported
            .iter()
            .map(|(name, states)| (name.as_str(), worst_state(states.values().copied())))
            .collect()
    } else {
        required
            .iter()
            .map(|(name, apps)| {
                let state = match reported.get(name) {
                    None => ChecksState::Pending,
                    Some(states) if apps.is_empty() => worst_state(states.values().copied()),
                    Some(states) => worst_state(apps.iter().map(|id| {
                        states
                            .get(&Some(*id))
                            .copied()
                            .unwrap_or(ChecksState::Pending)
                    })),
                };
                (name.as_str(), state)
            })
            .collect()
    };
    let failed: BTreeSet<String> = counted
        .iter()
        .filter(|(_, s)| *s == ChecksState::Failed)
        .map(|(n, _)| n.to_string())
        .collect();
    let state = if !failed.is_empty() {
        ChecksState::Failed
    } else if counted.is_empty() || counted.iter().any(|(_, s)| *s == ChecksState::Pending) {
        ChecksState::Pending
    } else {
        ChecksState::Passed
    };
    let progress = (!required.is_empty()).then(|| crate::policy::CheckProgress {
        passed: counted
            .iter()
            .filter(|(_, state)| *state == ChecksState::Passed)
            .count(),
        total: counted.len(),
        running: required.iter().any(|(name, apps)| {
            reported.get(name).is_some_and(|states| {
                states.iter().any(|(app, state)| {
                    *state == ChecksState::Pending
                        && (apps.is_empty() || app.is_some_and(|id| apps.contains(&id)))
                })
            })
        }),
    });
    (state, failed.into_iter().collect(), progress)
}

/// With no required name known (no rule, no protection, no explicit list)
/// every reported check counts, so a required check that has not reported
/// yet is not seen at all (live 2026-11-30, museum #92: `passed` 6 s after the
/// pull request opened, its required checks still queued). Such a pass also
/// needs GitHub to stop blocking the open pull request: `blocked` or not yet
/// computed stays pending.
pub(super) fn unblocked(state: ChecksState, unnamed: bool, pr: &PullRequest) -> ChecksState {
    let blocked = !matches!(pr.mergeability, Mergeability::Clean | Mergeability::Behind);
    if state == ChecksState::Passed && unnamed && pr.state == PullRequestState::Open && blocked {
        ChecksState::Pending
    } else {
        state
    }
}

impl Session<'_> {
    /// Whether the checks the base branch requires on `head` have not all
    /// concluded and none failed: a refused merge then waits for them.
    pub(super) async fn pending_checks(
        &self,
        base: &str,
        head: &str,
    ) -> GitHubResult<(bool, Option<crate::policy::CheckProgress>)> {
        let required = self.required_checks(short_branch(base)?).await?;
        let reported = self.reported_checks(commit_sha(head)?).await?;
        let (state, _, progress) = evaluate(&required, &reported);
        Ok((state == ChecksState::Pending, progress))
    }
}

fn apply_rules(required: &mut RequiredChecks, rules: &[Value]) {
    for rule in rules
        .iter()
        .filter(|r| r["type"] == "required_status_checks")
    {
        for check in rule["parameters"]["required_status_checks"]
            .as_array()
            .into_iter()
            .flatten()
        {
            require_check(required, check, "integration_id");
        }
    }
}

fn apply_branch_protection(required: &mut RequiredChecks, branch: &Value) {
    if branch["protected"] == true {
        let checks = &branch["protection"]["required_status_checks"];
        // Legacy contexts can repeat names from the structured checks.
        for context in checks["contexts"].as_array().into_iter().flatten() {
            if let Some(name) = context.as_str() {
                required.entry(name.to_string()).or_default();
            }
        }
        for check in checks["checks"].as_array().into_iter().flatten() {
            require_check(required, check, "app_id");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strict_runs_reduce_by_name_and_app() {
        let sha = "3440045dbbc004e2f22f40cbc42b60b51a366d5b";
        let names = [
            "fmt",
            "clippy",
            "tests (shard 1/6)",
            "tests (shard 2/6)",
            "tests (shard 3/6)",
            "tests (shard 4/6)",
            "tests (shard 5/6)",
            "tests (shard 6/6)",
        ];
        let cases: &[(&[&str], ChecksState)] = &[
            (&["success", "skipped"], ChecksState::Passed),
            (&["skipped", "success"], ChecksState::Passed),
            (&["success", "skipped", "failure"], ChecksState::Failed),
            (&["failure", "skipped", "success"], ChecksState::Failed),
            (&["success", "skipped", "cancelled"], ChecksState::Failed),
            (&["cancelled", "skipped", "success"], ChecksState::Failed),
            (&["skipped"], ChecksState::Pending),
            (&["skipped", "skipped"], ChecksState::Pending),
            (&["success", "queued", "skipped"], ChecksState::Pending),
            (&["success", "neutral"], ChecksState::Failed),
        ];
        for name in names {
            let required = BTreeMap::from([(name.to_owned(), BTreeSet::from([15368]))]);
            for (conclusions, expected) in cases {
                let mut reports = ReportedChecks::new();
                for conclusion in *conclusions {
                    let run = json!({
                        "name": name, "head_sha": sha, "app": {"id": 15368},
                        "status": if *conclusion == "queued" { "queued" } else { "completed" },
                        "conclusion": conclusion,
                    });
                    record_run(&mut reports, &run, sha, false).unwrap();
                }
                let (state, failed, _) = evaluate(&required, &reports);
                assert_eq!(state, *expected, "{name}: {conclusions:?}");
                assert_eq!(
                    failed.contains(&name.to_owned()),
                    *expected == ChecksState::Failed
                );
            }
            // A success from another App cannot satisfy the pinned producer.
            let mut reports = ReportedChecks::new();
            for (app, conclusion) in [(15368, "skipped"), (42, "success")] {
                let run = json!({
                    "name": name, "head_sha": sha, "app": {"id": app},
                    "status": "completed", "conclusion": conclusion,
                });
                record_run(&mut reports, &run, sha, false).unwrap();
            }
            assert_eq!(evaluate(&required, &reports).0, ChecksState::Pending);
        }
    }

    #[test]
    fn skipped_runs_preserve_sha_validation_and_permissive_reads() {
        let sha = "3440045dbbc004e2f22f40cbc42b60b51a366d5b";
        let run = json!({
            "name": "fmt", "head_sha": sha, "app": {"id": 15368},
            "status": "completed", "conclusion": "skipped",
        });
        let mut reports = ReportedChecks::new();
        assert!(record_run(&mut reports, &run, &"a".repeat(40), false).is_err());
        record_run(&mut reports, &run, sha, true).unwrap();
        assert_eq!(reports["fmt"][&Some(15368)], ChecksState::Passed);
    }
}
