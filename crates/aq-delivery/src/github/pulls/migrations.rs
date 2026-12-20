use super::*;
use crate::delivered_ancestry::{MIGRATIONS, migration};

impl Session<'_> {
    async fn migration_catalog(&self, head: &str) -> GitHubResult<BTreeMap<String, u32>> {
        #[derive(Deserialize)]
        struct Entry {
            path: String,
        }
        let head = commit_sha(head)?;
        let path = format!("/contents/{}", MIGRATIONS.trim_end_matches('/'));
        let entries: GitHubResult<Vec<Entry>> = self
            .call(ApiRequest::new(Method::GET, &path).query(&[("ref", head)]))
            .await;
        let entries = match entries {
            Err(GitHubApiError::NotFound) => {
                // Confirm that the token can read contents at this commit.
                // GitHub also returns 404 for an inaccessible repository.
                self.call::<Value>(
                    ApiRequest::new(Method::GET, "/contents").query(&[("ref", head)]),
                )
                .await?;
                return Ok(BTreeMap::new());
            }
            other => other?,
        };
        if entries.len() >= 1_000 {
            return Err(GitHubApiError::Protocol(
                "incomplete migration catalog".into(),
            ));
        }
        Ok(entries
            .into_iter()
            .filter_map(|entry| {
                let (number, _) = migration(entry.path.as_bytes())?;
                Some((entry.path, number))
            })
            .collect())
    }

    /// As in renumber-migrations.py, compare the PR's additions since the
    /// merge base against the order in the current base branch.
    pub(super) async fn migration_order(
        &self,
        head: &str,
        base: &str,
        queue_branch: Option<&str>,
        repo: &GitHubRepository,
    ) -> GitHubResult<Option<MergeOutcome>> {
        let branch = self.migration_catalog(head).await?;
        if branch.is_empty() || head == base {
            return Ok(None);
        }
        let main = self.migration_catalog(base).await?;
        #[derive(Deserialize)]
        struct Comparison {
            merge_base_commit: crate::policy::CommitOid,
        }
        let compare = format!("/compare/{base}...{head}");
        let comparison: Comparison = self
            .call(ApiRequest::new(Method::GET, &compare).query(&[("per_page", "1")]))
            .await?;
        let merge_base = comparison.merge_base_commit.sha;
        let ancestor;
        let original = if merge_base == base {
            &main
        } else if merge_base == head {
            return Ok(None);
        } else {
            ancestor = self.migration_catalog(&merge_base).await?;
            &ancestor
        };
        let first = main.values().copied().max().unwrap_or(0) + 1;
        let mut next = first;
        for (path, number) in branch {
            if original.contains_key(&path) {
                continue;
            }
            if number != next {
                return Ok(Some(MergeOutcome::MigrationOrderConflict {
                    message: format!(
                        "{path} has migration {number:04}; expected {next:04} after {base}"
                    ),
                }));
            }
            next += 1;
        }
        if next > first
            && let Some(branch) = queue_branch
            && self.migration_pending(repo, branch, base, first).await?
        {
            return Ok(Some(MergeOutcome::EnqueueDeferred));
        }
        Ok(None)
    }

    // Only new, correctly numbered migrations need this read. The queue is
    // the ordering authority. No reservations survive a dequeue or restart.
    async fn migration_pending(
        &self,
        repo: &GitHubRepository,
        branch: &str,
        base: &str,
        first: u32,
    ) -> GitHubResult<bool> {
        const QUERY: &str = r#"query($owner:String!,$name:String!,$branch:String!,$target:String!,$after:String){
            repository(owner:$owner,name:$name){
                ref(qualifiedName:$target){target{oid}}
                mergeQueue(branch:$branch){entries(first:100,after:$after){
                    nodes{pullRequest{headRefOid}} pageInfo{hasNextPage endCursor}
                }}
            }
        }"#;
        let incomplete = || GitHubApiError::Protocol("incomplete migration queue".into());
        let mut after = None::<String>;
        loop {
            let page: Value = self
                .graphql(
                    QUERY,
                    json!({
                        "owner":repo.owner,"name":repo.name,"branch":branch,"after":after,
                        "target":format!("refs/heads/{branch}")
                    }),
                )
                .await?;
            // A preceding PR can land between the initial tip lookup and this
            // queue read. An empty queue then says nothing about the old tip.
            let tip = page["repository"]["ref"]["target"]["oid"]
                .as_str()
                .ok_or_else(incomplete)?;
            if tip != base {
                return Ok(true);
            }
            let entries = &page["repository"]["mergeQueue"]["entries"];
            for entry in entries["nodes"].as_array().ok_or_else(incomplete)? {
                // The group's head includes other changes. Inspect the actual PR.
                let head = entry["pullRequest"]["headRefOid"]
                    .as_str()
                    .ok_or_else(incomplete)?;
                if self
                    .migration_catalog(head)
                    .await?
                    .values()
                    .any(|n| *n >= first)
                {
                    return Ok(true);
                }
            }
            let info = &entries["pageInfo"];
            if !info["hasNextPage"].as_bool().ok_or_else(incomplete)? {
                return Ok(false);
            }
            let next = info["endCursor"].as_str().ok_or_else(incomplete)?;
            if after.as_deref() == Some(next) {
                return Err(incomplete());
            }
            after = Some(next.to_owned());
        }
    }
}
